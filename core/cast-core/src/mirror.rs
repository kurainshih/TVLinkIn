//! 鏡像媒體通道的連線（規格書 3.3 模式 A、5.2）。
//!
//! 流程：發送端送 `START_MIRROR` → 接收端用 [`MirrorListener`] 開一個埠並回 `MIRROR_READY`
//! → 發送端用 [`MediaSink::connect`] 連過去，之後只有發送端往接收端單向送封包。
//!
//! 這裡只負責傳輸，不碰編解碼。網路跟不上時寧可丟畫面也不要累積延遲：
//! [`MediaSink`] 的佇列很短，滿了就丟，丟過影像後會要求編碼端補一個關鍵幀。

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cast_protocol::media::StreamType;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::media::{read_packet, write_packet, MediaError, MediaPacket};

/// 發送端佇列長度（封包數）。60 fps 時約半秒，再多就是延遲。
pub const SINK_QUEUE: usize = 48;

/// [`MediaSink::send`] 的結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Queued,
    /// 佇列滿了，封包被丟掉。
    Dropped,
    /// 連線已經斷了。
    Closed,
}

#[derive(Default)]
struct SinkShared {
    need_keyframe: AtomicBool,
    dropped: AtomicU64,
    sent_bytes: AtomicU64,
}

/// 發送端的媒體通道。可以複製給影像、音訊兩個執行緒共用；不需要在 tokio 執行緒裡呼叫。
#[derive(Clone)]
pub struct MediaSink {
    tx: mpsc::Sender<MediaPacket>,
    shared: Arc<SinkShared>,
}

impl MediaSink {
    /// 連到接收端的媒體埠，並在目前的 tokio 執行期啟動寫入任務。
    pub async fn connect(addr: SocketAddr) -> io::Result<Self> {
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "media connect timed out"))??;
        stream.set_nodelay(true)?;
        Ok(Self::spawn(stream))
    }

    fn spawn(stream: TcpStream) -> Self {
        let (tx, mut rx) = mpsc::channel::<MediaPacket>(SINK_QUEUE);
        let shared = Arc::new(SinkShared::default());
        let task_shared = shared.clone();
        tokio::spawn(async move {
            let mut w = BufWriter::with_capacity(256 * 1024, stream);
            while let Some(p) = rx.recv().await {
                let len = p.payload.len() as u64;
                if let Err(e) = write_packet(&mut w, &p).await {
                    tracing::debug!(error = %e, "media sink write failed");
                    break;
                }
                // 佇列裡沒有下一個封包才 flush，連續封包合併成一次系統呼叫。
                if rx.is_empty() {
                    if let Err(e) = w.flush().await {
                        tracing::debug!(error = %e, "media sink flush failed");
                        break;
                    }
                }
                task_shared.sent_bytes.fetch_add(len, Ordering::Relaxed);
            }
            let _ = w.shutdown().await;
        });
        Self { tx, shared }
    }

    /// 送出一個封包，不會阻塞。
    pub fn send(&self, packet: MediaPacket) -> SendOutcome {
        let is_video = packet.stream_type == StreamType::Video;
        match self.tx.try_send(packet) {
            Ok(()) => SendOutcome::Queued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                if is_video {
                    self.shared.need_keyframe.store(true, Ordering::Relaxed);
                }
                SendOutcome::Dropped
            }
            Err(mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
        }
    }

    /// 之前丟過影像封包（解碼端缺了參考幀），讀取後清除。
    pub fn take_keyframe_request(&self) -> bool {
        self.shared.need_keyframe.swap(false, Ordering::Relaxed)
    }

    /// 要求下一幀用關鍵幀（例如收到電視的 `REQUEST_IDR`）。
    pub fn request_keyframe(&self) {
        self.shared.need_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn dropped_packets(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// 已經寫出去的負載位元組數（用來算目前碼率）。
    pub fn sent_bytes(&self) -> u64 {
        self.shared.sent_bytes.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// 接收端：等待發送端連到媒體通道。
pub struct MirrorListener {
    listener: TcpListener,
}

impl MirrorListener {
    /// 在所有網卡上開一個隨機埠。
    pub async fn bind() -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(("0.0.0.0", 0)).await?,
        })
    }

    pub fn port(&self) -> io::Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    /// 等待來自 `expected` 這個位址的連線（其他來源會被忽略）。
    pub async fn accept_from(self, expected: IpAddr, wait: Duration) -> io::Result<MediaSource> {
        let fut = async {
            loop {
                let (stream, addr) = self.listener.accept().await?;
                if same_host(addr.ip(), expected) {
                    stream.set_nodelay(true)?;
                    return Ok(MediaSource { stream });
                }
                tracing::warn!(%addr, %expected, "media connection from unexpected host");
            }
        };
        tokio::time::timeout(wait, fut)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "sender never connected"))?
    }
}

/// IPv4 與 IPv4-mapped IPv6 視為同一台。
fn same_host(a: IpAddr, b: IpAddr) -> bool {
    let norm = |ip: IpAddr| match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    norm(a) == norm(b)
}

/// 接收端的媒體通道。
pub struct MediaSource {
    stream: TcpStream,
}

impl MediaSource {
    /// 讀下一個封包；對方關閉連線時回傳 `Ok(None)`。
    pub async fn next(&mut self) -> Result<Option<MediaPacket>, MediaError> {
        match read_packet(&mut self.stream).await {
            Ok(p) => Ok(Some(p)),
            Err(MediaError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_protocol::media::FLAG_KEYFRAME;
    use std::net::Ipv4Addr;

    fn video(ts: u64, n: usize) -> MediaPacket {
        MediaPacket {
            stream_type: StreamType::Video,
            flags: FLAG_KEYFRAME,
            timestamp_us: ts,
            payload: vec![7; n],
        }
    }

    #[tokio::test]
    async fn packets_arrive_in_order() {
        let listener = MirrorListener::bind().await.unwrap();
        let port = listener.port().unwrap();
        let accept =
            tokio::spawn(listener.accept_from(Ipv4Addr::LOCALHOST.into(), Duration::from_secs(5)));
        let sink = MediaSink::connect((Ipv4Addr::LOCALHOST, port).into())
            .await
            .unwrap();
        let mut source = accept.await.unwrap().unwrap();
        for i in 0..10 {
            assert_eq!(sink.send(video(i, 1000 + i as usize)), SendOutcome::Queued);
        }
        for i in 0..10 {
            let p = source.next().await.unwrap().unwrap();
            assert_eq!(p.timestamp_us, i);
            assert_eq!(p.payload.len(), 1000 + i as usize);
        }
        drop(sink);
        assert!(source.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn full_queue_drops_and_asks_for_keyframe() {
        let listener = MirrorListener::bind().await.unwrap();
        let port = listener.port().unwrap();
        // 接收端不讀，讓 TCP 緩衝與佇列塞滿。
        let accept =
            tokio::spawn(listener.accept_from(Ipv4Addr::LOCALHOST.into(), Duration::from_secs(5)));
        let sink = MediaSink::connect((Ipv4Addr::LOCALHOST, port).into())
            .await
            .unwrap();
        let _source = accept.await.unwrap().unwrap();
        let mut dropped = false;
        for i in 0..2_000 {
            if sink.send(video(i, 64 * 1024)) == SendOutcome::Dropped {
                dropped = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(dropped);
        assert!(sink.take_keyframe_request());
        assert!(!sink.take_keyframe_request());
    }

    #[test]
    fn mapped_ipv6_is_same_host() {
        let v4: IpAddr = "192.168.1.5".parse().unwrap();
        let mapped: IpAddr = "::ffff:192.168.1.5".parse().unwrap();
        assert!(same_host(v4, mapped));
        assert!(!same_host(v4, "192.168.1.6".parse().unwrap()));
    }
}
