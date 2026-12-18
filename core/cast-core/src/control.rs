//! 控制通道（規格書 3.2、5.1）。
//!
//! TCP（`TCP_NODELAY`）+ 長度前綴 JSON。連線建立後：
//!
//! 1. 發送端送 `HELLO`，接收端回 `HELLO_ACK`（可拒絕，供日後 PIN / 允許確認框使用）。
//! 2. 雙方每 3 秒送一次 `HEARTBEAT`，10 秒沒收到任何訊息即判定斷線。
//!
//! 連線建立後由背景任務負責讀寫與心跳，使用者透過 [`ControlSession`]
//! 收事件、透過 [`SessionHandle`] 送訊息。

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use cast_protocol::control::{
    check_frame_len, ControlMessage, FrameError, PeerInfo, HEARTBEAT_INTERVAL_MS,
    HEARTBEAT_TIMEOUT_MS,
};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, ToSocketAddrs};
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("unexpected message during handshake: {0:?}")]
    UnexpectedMessage(Box<ControlMessage>),
    #[error("connection rejected by receiver: {0}")]
    Rejected(String),
}

/// 時間參數；預設值即規格書數值，測試可縮短。
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub handshake_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(HEARTBEAT_INTERVAL_MS),
            heartbeat_timeout: Duration::from_millis(HEARTBEAT_TIMEOUT_MS),
            handshake_timeout: Duration::from_secs(5),
        }
    }
}

/// 寫入一則控制訊息。
pub async fn write_message<W: AsyncWrite + Unpin>(
    w: &mut W,
    msg: &ControlMessage,
) -> Result<(), ControlError> {
    w.write_all(&msg.encode_frame()?).await?;
    w.flush().await?;
    Ok(())
}

/// 讀取一則控制訊息。注意：此函式不是 cancel-safe。
pub async fn read_message<R: AsyncRead + Unpin>(r: &mut R) -> Result<ControlMessage, ControlError> {
    let len = check_frame_len(r.read_u32().await?)?;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(ControlMessage::decode_body(&body)?)
}

/// 連線結束原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// 對方送出 BYE。
    PeerBye(Option<String>),
    /// 超過心跳逾時沒收到訊息。
    HeartbeatTimeout,
    /// 本端呼叫 close 或所有 handle 都已釋放。
    Local,
    /// 連線錯誤或對方直接斷線。
    Io(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// 收到訊息（心跳不會出現在這裡）。
    Message(ControlMessage),
    /// 連線已結束，之後不會再有事件。
    Closed(CloseReason),
}

enum Outgoing {
    Message(ControlMessage),
    Close(Option<String>),
}

/// 可複製的送訊息把手。
#[derive(Clone)]
pub struct SessionHandle {
    tx: mpsc::UnboundedSender<Outgoing>,
    rtt_ms: Arc<AtomicU32>,
}

const RTT_UNKNOWN: u32 = u32::MAX;

impl SessionHandle {
    /// 送出訊息；連線已關閉時回傳 `false`。
    pub fn send(&self, msg: ControlMessage) -> bool {
        self.tx.send(Outgoing::Message(msg)).is_ok()
    }

    /// 送出 BYE 並關閉連線。
    pub fn close(&self, reason: Option<String>) {
        let _ = self.tx.send(Outgoing::Close(reason));
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// 最近一次心跳量到的來回延遲（毫秒）；還沒量到時回傳 `None`。
    pub fn rtt_ms(&self) -> Option<u32> {
        match self.rtt_ms.load(Ordering::Relaxed) {
            RTT_UNKNOWN => None,
            v => Some(v),
        }
    }
}

/// 已完成交握的控制連線。
pub struct ControlSession {
    peer: PeerInfo,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    token: Option<String>,
    handle: SessionHandle,
    events: mpsc::UnboundedReceiver<SessionEvent>,
}

impl ControlSession {
    /// 發送端：連線到接收端並完成 HELLO 交握。
    pub async fn connect(
        addr: impl ToSocketAddrs,
        local: PeerInfo,
        token: Option<String>,
        config: SessionConfig,
    ) -> Result<Self, ControlError> {
        let fut = async {
            let mut stream = TcpStream::connect(addr).await?;
            stream.set_nodelay(true)?;
            write_message(&mut stream, &ControlMessage::Hello { peer: local, token }).await?;
            match read_message(&mut stream).await? {
                ControlMessage::HelloAck {
                    peer,
                    accepted: true,
                    token,
                    ..
                } => Ok((stream, peer, token)),
                ControlMessage::HelloAck { reason, .. } => Err(ControlError::Rejected(
                    reason.unwrap_or_else(|| "rejected".into()),
                )),
                other => Err(ControlError::UnexpectedMessage(Box::new(other))),
            }
        };
        let (stream, peer, token) = timeout(config.handshake_timeout, fut)
            .await
            .map_err(|_| ControlError::HandshakeTimeout)??;
        Self::spawn(stream, peer, token, config)
    }

    fn spawn(
        stream: TcpStream,
        peer: PeerInfo,
        token: Option<String>,
        config: SessionConfig,
    ) -> Result<Self, ControlError> {
        let peer_addr = stream.peer_addr()?;
        let local_addr = stream.local_addr()?;
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let rtt_ms = Arc::new(AtomicU32::new(RTT_UNKNOWN));
        tokio::spawn(run_session(stream, out_rx, ev_tx, config, rtt_ms.clone()));
        Ok(Self {
            peer,
            peer_addr,
            local_addr,
            token,
            handle: SessionHandle { tx: out_tx, rtt_ms },
            events: ev_rx,
        })
    }

    /// 對方在交握時提供的設備資訊。
    pub fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 交握時取得的配對 Token（發送端應保存以便下次免驗證）。
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn handle(&self) -> SessionHandle {
        self.handle.clone()
    }

    pub fn send(&self, msg: ControlMessage) -> bool {
        self.handle.send(msg)
    }

    /// 等待下一個事件；收到 [`SessionEvent::Closed`] 後回傳 `None`。
    pub async fn next_event(&mut self) -> Option<SessionEvent> {
        self.events.recv().await
    }

    /// 拆成把手與事件接收端，方便交給不同任務。
    pub fn split(self) -> (SessionHandle, mpsc::UnboundedReceiver<SessionEvent>) {
        (self.handle, self.events)
    }
}

async fn run_session(
    stream: TcpStream,
    mut out_rx: mpsc::UnboundedReceiver<Outgoing>,
    ev_tx: mpsc::UnboundedSender<SessionEvent>,
    config: SessionConfig,
    rtt_ms: Arc<AtomicU32>,
) {
    let (mut reader, mut writer) = stream.into_split();

    // 讀取不是 cancel-safe，因此放在獨立任務，用 channel 傳回主迴圈。
    let (in_tx, mut in_rx) = mpsc::unbounded_channel();
    let read_task = tokio::spawn(async move {
        loop {
            let res = read_message(&mut reader).await;
            let stop = res.is_err();
            if in_tx.send(res).is_err() || stop {
                break;
            }
        }
    });

    let mut heartbeat = tokio::time::interval(config.heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_seen = Instant::now();
    let mut seq: u64 = 0;
    let mut ping_sent: Option<(u64, Instant)> = None;

    let reason = loop {
        let deadline = last_seen + config.heartbeat_timeout;
        tokio::select! {
            incoming = in_rx.recv() => match incoming {
                Some(Ok(ControlMessage::Heartbeat { seq })) => {
                    last_seen = Instant::now();
                    if let Some(seq) = seq {
                        let ack = ControlMessage::HeartbeatAck { seq };
                        if let Err(e) = write_message(&mut writer, &ack).await {
                            break CloseReason::Io(e.to_string());
                        }
                    }
                }
                Some(Ok(ControlMessage::HeartbeatAck { seq })) => {
                    last_seen = Instant::now();
                    if let Some((sent_seq, at)) = ping_sent {
                        if sent_seq == seq {
                            let ms = at.elapsed().as_millis().min(u128::from(RTT_UNKNOWN - 1)) as u32;
                            rtt_ms.store(ms, Ordering::Relaxed);
                            ping_sent = None;
                        }
                    }
                }
                Some(Ok(ControlMessage::Bye { reason })) => break CloseReason::PeerBye(reason),
                Some(Ok(msg)) => {
                    last_seen = Instant::now();
                    let _ = ev_tx.send(SessionEvent::Message(msg));
                }
                Some(Err(e)) => break CloseReason::Io(e.to_string()),
                None => break CloseReason::Io("reader stopped".into()),
            },
            outgoing = out_rx.recv() => match outgoing {
                Some(Outgoing::Message(msg)) => {
                    if let Err(e) = write_message(&mut writer, &msg).await {
                        break CloseReason::Io(e.to_string());
                    }
                }
                Some(Outgoing::Close(reason)) => {
                    let _ = write_message(&mut writer, &ControlMessage::Bye { reason }).await;
                    break CloseReason::Local;
                }
                None => {
                    let _ = write_message(&mut writer, &ControlMessage::Bye { reason: None }).await;
                    break CloseReason::Local;
                }
            },
            _ = heartbeat.tick() => {
                seq += 1;
                ping_sent = Some((seq, Instant::now()));
                let msg = ControlMessage::Heartbeat { seq: Some(seq) };
                if let Err(e) = write_message(&mut writer, &msg).await {
                    break CloseReason::Io(e.to_string());
                }
            }
            _ = tokio::time::sleep_until(deadline) => break CloseReason::HeartbeatTimeout,
        }
    };

    tracing::debug!(?reason, "control session closed");
    read_task.abort();
    let _ = writer.shutdown().await;
    let _ = ev_tx.send(SessionEvent::Closed(reason));
}

/// 接收端：監聽控制通道。
pub struct ControlListener {
    listener: TcpListener,
    config: SessionConfig,
}

impl ControlListener {
    pub async fn bind(
        addr: impl ToSocketAddrs,
        config: SessionConfig,
    ) -> Result<Self, ControlError> {
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
            config,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// 等待下一個送出 HELLO 的連線。交握失敗的連線會被略過。
    pub async fn accept(&self) -> Result<IncomingConnection, ControlError> {
        loop {
            let (mut stream, addr) = self.listener.accept().await?;
            stream.set_nodelay(true)?;
            match timeout(self.config.handshake_timeout, read_message(&mut stream)).await {
                Ok(Ok(ControlMessage::Hello { peer, token })) => {
                    return Ok(IncomingConnection {
                        stream,
                        peer,
                        token,
                        config: self.config,
                    })
                }
                Ok(Ok(other)) => tracing::warn!(%addr, ?other, "expected HELLO"),
                Ok(Err(e)) => tracing::warn!(%addr, error = %e, "handshake failed"),
                Err(_) => tracing::warn!(%addr, "handshake timed out"),
            }
        }
    }
}

/// 已收到 HELLO、等待接收端決定是否接受的連線。
///
/// 規格書 3.2 的「允許 / 拒絕」確認框或 PIN 驗證就在這一步進行。
pub struct IncomingConnection {
    stream: TcpStream,
    peer: PeerInfo,
    token: Option<String>,
    config: SessionConfig,
}

impl IncomingConnection {
    pub fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    /// 發送端帶來的配對 Token。
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.peer_addr()
    }

    /// 接受連線；`token` 會回傳給發送端保存。
    pub async fn accept(
        mut self,
        local: PeerInfo,
        token: Option<String>,
    ) -> Result<ControlSession, ControlError> {
        let ack = ControlMessage::HelloAck {
            peer: local,
            accepted: true,
            token: token.clone(),
            reason: None,
        };
        write_message(&mut self.stream, &ack).await?;
        ControlSession::spawn(self.stream, self.peer, token, self.config)
    }

    /// 拒絕連線。
    pub async fn reject(mut self, local: PeerInfo, reason: &str) -> Result<(), ControlError> {
        let ack = ControlMessage::HelloAck {
            peer: local,
            accepted: false,
            token: None,
            reason: Some(reason.to_string()),
        };
        write_message(&mut self.stream, &ack).await?;
        let _ = self.stream.shutdown().await;
        Ok(())
    }
}
