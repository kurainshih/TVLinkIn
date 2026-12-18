//! 手機發送端（規格書 Phase 3）。
//!
//! Android 用 MediaProjection + MediaCodec 硬體編碼，把編好的 H.264 / HEVC 封包和
//! 16-bit PCM 交給 [`CastSender`]；這裡負責探索電視、配對（允許或 PIN）、
//! 控制通道、媒體通道、動態碼率，以及斷線後自動重連並恢復鏡像（規格書 Phase 4）。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cast_core::bitrate::BitrateController;
use cast_core::control::{
    CloseReason, ControlError, ControlSession, PinRequest, SessionConfig, SessionEvent,
    SessionHandle,
};
use cast_core::discovery::{Browser, DiscoveryEvent};
use cast_core::media::MediaPacket;
use cast_core::mirror::{MediaSink, SendOutcome};
use cast_protocol::control::{AudioCodec, AudioFormat, ControlMessage, PeerInfo, VideoCodec};
use cast_protocol::media::{StreamType, FLAG_CODEC_CONFIG, FLAG_KEYFRAME};
use cast_protocol::PROTOCOL_VERSION;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};

use crate::CastError;

/// 等電視準備好媒體埠的時間上限。
const MIRROR_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 斷線後嘗試重連多久。
const RECONNECT_FOR: Duration = Duration::from_secs(30);
/// 兩次重連嘗試的間隔。
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
/// 動態碼率的最低值。
const MIN_BITRATE_BPS: u32 = 1_000_000;

/// 掃描到的電視。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TvDevice {
    pub device_id: String,
    pub device_name: String,
    /// `ip:port`，交給 [`CastSender::connect`]。
    pub address: String,
    pub max_res: String,
    pub codecs: Vec<String>,
}

/// 連線成功的結果。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConnectedTv {
    pub device_id: String,
    pub device_name: String,
    /// 電視發的配對 Token，請保存下來，下次連線帶上就不必再確認。
    pub token: Option<String>,
}

/// 鏡像參數。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MirrorRequest {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// `video/avc` 或 `video/hevc`。
    pub video_mime: String,
    pub bitrate_bps: u32,
    /// 沒有聲音時為 `None`。
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u8>,
    /// `audio/raw`（交錯 16-bit PCM，預設）或 `audio/opus`（每次 `send_audio` 一個 Opus 封包，
    /// 電視要宣告支援 `opus`）。
    pub audio_mime: Option<String>,
}

/// 由 Kotlin 實作的事件回呼，都在背景執行緒呼叫。
#[uniffi::export(with_foreign)]
pub trait SenderListener: Send + Sync {
    fn on_device_found(&self, device: TvDevice);
    fn on_device_lost(&self, device_id: String);
    /// 電視要求輸入畫面上的 4 位數 PIN。請讓使用者輸入後回傳；回 `None` 表示取消。
    /// 這個呼叫可以阻塞，等使用者輸入完。
    fn on_pin_required(&self, attempts_left: u8, retry: bool) -> Option<String>;
    /// 請編碼器馬上送一張關鍵影格。
    fn on_keyframe_request(&self);
    /// 網路狀況改變，請把編碼器碼率改成這個值。
    fn on_bitrate_change(&self, bitrate_bps: u32);
    /// 斷線了，正在自動重連。
    fn on_reconnecting(&self);
    /// 重連成功；若原本在鏡像，鏡像已經恢復。
    fn on_reconnected(&self);
    /// 電視結束鏡像（使用者在電視上按返回，或發生錯誤）。
    fn on_mirror_stop(&self, reason: String);
    /// 連線結束且無法重連。
    fn on_disconnected(&self, reason: String);
}

#[derive(Clone)]
struct Target {
    addr: SocketAddr,
    token: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// 每次使用者連線或中斷都加一，舊的背景任務看到不同就停手。
    generation: u64,
    target: Option<Target>,
    session: Option<SessionHandle>,
    sink: Option<MediaSink>,
    mirror: Option<MirrorRequest>,
    ready: Option<oneshot::Sender<u16>>,
    bitrate: Option<BitrateController>,
    discovery: Option<Browser>,
}

/// 手機發送端核心。
#[derive(uniffi::Object)]
pub struct CastSender {
    runtime: Runtime,
    local: PeerInfo,
    listener: Arc<dyn SenderListener>,
    inner: Arc<Mutex<Inner>>,
    /// 電視回報丟掉的影格數（累計）。
    tv_dropped: Arc<AtomicU64>,
}

#[uniffi::export]
impl CastSender {
    #[uniffi::constructor]
    pub fn new(
        device_id: String,
        device_name: String,
        listener: Arc<dyn SenderListener>,
    ) -> Result<Arc<Self>, CastError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lancast-send")
            .enable_all()
            .build()
            .map_err(crate::net_err)?;
        let local = PeerInfo {
            protocol_version: PROTOCOL_VERSION,
            device_id,
            device_name,
            codecs: vec!["h264".into(), "hevc".into()],
            max_res: String::new(),
        };
        let sender = Arc::new(Self {
            runtime,
            local,
            listener,
            inner: Arc::new(Mutex::new(Inner::default())),
            tv_dropped: Arc::new(AtomicU64::new(0)),
        });
        sender.runtime.spawn(bitrate_loop(
            Arc::downgrade(&sender.inner),
            sender.listener.clone(),
            sender.tv_dropped.clone(),
        ));
        Ok(sender)
    }

    /// 開始掃描電視（記得先拿 Wi-Fi 的 MulticastLock）。
    pub fn start_discovery(&self) -> Result<(), CastError> {
        let (browser, mut events) =
            Browser::start(Some(self.local.device_id.clone())).map_err(|e| {
                CastError::Discovery {
                    detail: e.to_string(),
                }
            })?;
        self.lock().discovery = Some(browser);
        let listener = self.listener.clone();
        self.runtime.spawn(async move {
            let mut names: HashMap<String, String> = HashMap::new();
            while let Some(ev) = events.recv().await {
                match ev {
                    DiscoveryEvent::Found(d) => {
                        let Some(ip) = d.preferred_addr() else {
                            continue;
                        };
                        names.insert(d.fullname.clone(), d.txt.id.clone());
                        listener.on_device_found(TvDevice {
                            device_id: d.txt.id,
                            device_name: d.txt.name,
                            address: SocketAddr::new(ip, d.port).to_string(),
                            max_res: d.txt.max_res,
                            codecs: d.txt.codecs,
                        });
                    }
                    DiscoveryEvent::Lost { fullname } => {
                        if let Some(id) = names.remove(&fullname) {
                            listener.on_device_lost(id);
                        }
                    }
                }
            }
        });
        Ok(())
    }

    pub fn stop_discovery(&self) {
        self.lock().discovery = None;
    }

    /// 連線到電視（會阻塞，請在背景執行緒呼叫）。`token` 是上次保存的配對 Token。
    pub fn connect(
        &self,
        address: String,
        token: Option<String>,
    ) -> Result<ConnectedTv, CastError> {
        let addr: SocketAddr = address.parse().map_err(|_| CastError::Network {
            detail: format!("invalid address: {address}"),
        })?;
        let generation = {
            let mut inner = self.lock();
            close_link(&mut inner);
            inner.generation += 1;
            inner.generation
        };
        let session = self
            .runtime
            .block_on(connect_session(
                addr,
                self.local.clone(),
                token,
                Some(self.listener.clone()),
            ))
            .map_err(control_err)?;
        let tv = ConnectedTv {
            device_id: session.peer().device_id.clone(),
            device_name: session.peer().device_name.clone(),
            token: session.token().map(str::to_string),
        };
        let mut inner = self.lock();
        if inner.generation != generation {
            return Err(CastError::Network {
                detail: "cancelled".into(),
            });
        }
        inner.target = Some(Target {
            addr,
            token: tv.token.clone(),
        });
        self.install(&mut inner, session, generation);
        Ok(tv)
    }

    /// 開始鏡像（會阻塞到電視準備好）。之後用 [`Self::send_video`] / [`Self::send_audio`] 送資料。
    pub fn start_mirror(&self, request: MirrorRequest) -> Result<(), CastError> {
        let generation = self.lock().generation;
        self.runtime
            .block_on(start_mirror(
                self.inner.clone(),
                generation,
                request,
                self.tv_dropped.clone(),
            ))
            .map_err(|detail| CastError::Network { detail })
    }

    /// 送一個編碼好的影像封包（Annex-B）。重連中或沒在鏡像時會直接丟掉。
    /// 回傳 `false` 表示封包沒送出（佇列滿或沒有連線）。
    pub fn send_video(
        &self,
        data: Vec<u8>,
        timestamp_us: u64,
        keyframe: bool,
        codec_config: bool,
    ) -> bool {
        let mut flags = 0;
        if keyframe {
            flags |= FLAG_KEYFRAME;
        }
        if codec_config {
            flags |= FLAG_CODEC_CONFIG;
        }
        self.send(MediaPacket {
            stream_type: StreamType::Video,
            flags,
            timestamp_us,
            payload: data,
        })
    }

    /// 送一段交錯 16-bit little-endian PCM。
    pub fn send_audio(&self, data: Vec<u8>, timestamp_us: u64) -> bool {
        self.send(MediaPacket {
            stream_type: StreamType::Audio,
            flags: 0,
            timestamp_us,
            payload: data,
        })
    }

    /// 停止鏡像但保留連線。
    pub fn stop_mirror(&self) {
        let mut inner = self.lock();
        inner.mirror = None;
        inner.sink = None;
        inner.bitrate = None;
        if let Some(s) = &inner.session {
            s.send(ControlMessage::StopMirror { reason: None });
        }
    }

    /// 中斷連線，不會自動重連。
    pub fn disconnect(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        close_link(&mut inner);
        inner.target = None;
    }

    pub fn is_connected(&self) -> bool {
        self.lock().session.as_ref().is_some_and(|s| !s.is_closed())
    }

    /// 控制通道最近一次量到的來回延遲（毫秒）。
    pub fn rtt_ms(&self) -> Option<u32> {
        self.lock().session.as_ref().and_then(|s| s.rtt_ms())
    }
}

impl CastSender {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    fn send(&self, packet: MediaPacket) -> bool {
        let sink = self.lock().sink.clone();
        let Some(sink) = sink else {
            return false;
        };
        let outcome = sink.send(packet);
        if sink.take_keyframe_request() {
            // 丟過影像封包，電視那邊少了參考幀。
            self.listener.on_keyframe_request();
        }
        outcome == SendOutcome::Queued
    }

    fn install(&self, inner: &mut Inner, session: ControlSession, generation: u64) {
        install(
            inner,
            session,
            generation,
            self.inner.clone(),
            self.listener.clone(),
            self.local.clone(),
            self.tv_dropped.clone(),
            self.runtime.handle().clone(),
        );
    }
}

impl Drop for CastSender {
    fn drop(&mut self) {
        self.disconnect();
        self.stop_discovery();
    }
}

fn lock(inner: &Mutex<Inner>) -> std::sync::MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

fn close_link(inner: &mut Inner) {
    inner.sink = None;
    inner.mirror = None;
    inner.bitrate = None;
    inner.ready = None;
    if let Some(s) = inner.session.take() {
        s.close(None);
    }
}

fn control_err(e: ControlError) -> CastError {
    match e {
        ControlError::PinRequired => CastError::PinRequired,
        ControlError::Rejected(reason) => CastError::Rejected { reason },
        other => crate::net_err(other),
    }
}

async fn connect_session(
    addr: SocketAddr,
    local: PeerInfo,
    token: Option<String>,
    pin_listener: Option<Arc<dyn SenderListener>>,
) -> Result<ControlSession, ControlError> {
    let prompt = pin_listener.map(|listener| {
        let (tx, mut rx) = mpsc::channel::<PinRequest>(1);
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                let listener = listener.clone();
                let pin = tokio::task::spawn_blocking(move || {
                    listener.on_pin_required(req.attempts_left, req.retry)
                })
                .await
                .ok()
                .flatten();
                let _ = req.reply.send(pin);
            }
        });
        tx
    });
    ControlSession::connect_with_pin(addr, local, token, SessionConfig::default(), prompt).await
}

#[allow(clippy::too_many_arguments)]
fn install(
    inner: &mut Inner,
    session: ControlSession,
    generation: u64,
    shared: Arc<Mutex<Inner>>,
    listener: Arc<dyn SenderListener>,
    local: PeerInfo,
    tv_dropped: Arc<AtomicU64>,
    rt: tokio::runtime::Handle,
) {
    let (handle, events) = session.split();
    inner.session = Some(handle);
    rt.spawn(session_loop(
        events, generation, shared, listener, local, tv_dropped,
    ));
}

/// 處理電視送來的訊息；斷線時自動重連。
async fn session_loop(
    mut events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    generation: u64,
    shared: Arc<Mutex<Inner>>,
    listener: Arc<dyn SenderListener>,
    local: PeerInfo,
    tv_dropped: Arc<AtomicU64>,
) {
    let reason = loop {
        match events.recv().await {
            Some(SessionEvent::Message(ControlMessage::RequestIdr)) => {
                listener.on_keyframe_request()
            }
            Some(SessionEvent::Message(ControlMessage::MirrorReady { media_port })) => {
                if let Some(tx) = lock(&shared).ready.take() {
                    let _ = tx.send(media_port);
                }
            }
            Some(SessionEvent::Message(ControlMessage::MirrorFeedback { dropped_frames })) => {
                tv_dropped.fetch_add(u64::from(dropped_frames), Ordering::Relaxed);
            }
            Some(SessionEvent::Message(ControlMessage::StopMirror { reason })) => {
                let was_mirroring = {
                    let mut inner = lock(&shared);
                    if inner.generation != generation {
                        return;
                    }
                    inner.sink = None;
                    inner.bitrate = None;
                    inner.mirror.take().is_some()
                };
                if was_mirroring {
                    listener.on_mirror_stop(reason.unwrap_or_else(|| "stopped on TV".into()));
                }
            }
            Some(SessionEvent::Message(other)) => tracing::debug!(?other, "ignored"),
            Some(SessionEvent::Closed(reason)) => break reason,
            None => break CloseReason::Local,
        }
    };

    // 使用者自己中斷，或已經換了一條連線。
    let target = {
        let mut inner = lock(&shared);
        if inner.generation != generation {
            return;
        }
        inner.session = None;
        inner.sink = None;
        inner.target.clone()
    };
    let Some(target) = target else {
        return;
    };
    if matches!(reason, CloseReason::Local) {
        return;
    }
    // 電視主動說再見（例如被別台取代、電視關 App）就不重連。
    if let CloseReason::PeerBye(r) = &reason {
        {
            let mut inner = lock(&shared);
            inner.mirror = None;
            inner.bitrate = None;
        }
        listener.on_disconnected(r.clone().unwrap_or_else(|| "closed by TV".into()));
        return;
    }

    listener.on_reconnecting();
    let deadline = tokio::time::Instant::now() + RECONNECT_FOR;
    let mut last_error = format!("{reason:?}");
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(RECONNECT_EVERY).await;
        if lock(&shared).generation != generation {
            return;
        }
        // 重連不再跳 PIN：沒有 Token 或 Token 失效就放棄。
        match connect_session(target.addr, local.clone(), target.token.clone(), None).await {
            Ok(session) => {
                let mirror = {
                    let mut inner = lock(&shared);
                    if inner.generation != generation {
                        drop(session);
                        return;
                    }
                    install(
                        &mut inner,
                        session,
                        generation,
                        shared.clone(),
                        listener.clone(),
                        local.clone(),
                        tv_dropped.clone(),
                        tokio::runtime::Handle::current(),
                    );
                    inner.mirror.clone()
                };
                if let Some(request) = mirror {
                    if let Err(e) =
                        start_mirror(shared.clone(), generation, request, tv_dropped.clone()).await
                    {
                        lock(&shared).mirror = None;
                        listener.on_mirror_stop(e);
                    } else {
                        listener.on_keyframe_request();
                    }
                }
                listener.on_reconnected();
                return;
            }
            Err(e @ (ControlError::PinRequired | ControlError::Rejected(_))) => {
                last_error = e.to_string();
                break;
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    {
        let mut inner = lock(&shared);
        if inner.generation != generation {
            return;
        }
        inner.mirror = None;
        inner.bitrate = None;
    }
    listener.on_disconnected(last_error);
}

async fn start_mirror(
    shared: Arc<Mutex<Inner>>,
    generation: u64,
    request: MirrorRequest,
    tv_dropped: Arc<AtomicU64>,
) -> Result<(), String> {
    let codec = match request.video_mime.as_str() {
        "video/hevc" => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    };
    let audio = match (request.audio_sample_rate, request.audio_channels) {
        (Some(sample_rate), Some(channels)) => Some(AudioFormat {
            codec: match request.audio_mime.as_deref() {
                Some("audio/opus") => AudioCodec::Opus,
                _ => AudioCodec::PcmS16le,
            },
            sample_rate,
            channels,
        }),
        _ => None,
    };
    let (tx, rx) = oneshot::channel();
    let ip: IpAddr = {
        let mut inner = lock(&shared);
        if inner.generation != generation {
            return Err("cancelled".into());
        }
        let (Some(session), Some(target)) = (&inner.session, &inner.target) else {
            return Err("not connected".into());
        };
        let ip = target.addr.ip();
        session.send(ControlMessage::StartMirror {
            width: request.width,
            height: request.height,
            fps: request.fps,
            codec,
            bitrate_bps: u64::from(request.bitrate_bps),
            audio,
        });
        inner.sink = None;
        inner.ready = Some(tx);
        ip
    };
    let port = tokio::time::timeout(MIRROR_READY_TIMEOUT, rx)
        .await
        .map_err(|_| "TV did not get ready in time".to_string())?
        .map_err(|_| "connection closed".to_string())?;
    let sink = MediaSink::connect(SocketAddr::new(ip, port))
        .await
        .map_err(|e| format!("cannot open media channel: {e}"))?;
    let mut inner = lock(&shared);
    if inner.generation != generation {
        return Err("cancelled".into());
    }
    tv_dropped.store(0, Ordering::Relaxed);
    inner.bitrate = Some(BitrateController::new(
        request.bitrate_bps,
        MIN_BITRATE_BPS.min(request.bitrate_bps),
    ));
    inner.mirror = Some(request);
    inner.sink = Some(sink);
    Ok(())
}

/// 每秒看一次丟包狀況，必要時通知 Kotlin 改碼率。
async fn bitrate_loop(
    inner: std::sync::Weak<Mutex<Inner>>,
    listener: Arc<dyn SenderListener>,
    tv_dropped: Arc<AtomicU64>,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_sink_dropped = 0u64;
    let mut last_tv_dropped = 0u64;
    loop {
        tick.tick().await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let change = {
            let mut guard = lock(&inner);
            let sink_dropped = guard.sink.as_ref().map_or(0, |s| s.dropped_packets());
            let tv = tv_dropped.load(Ordering::Relaxed);
            let congested =
                sink_dropped.saturating_sub(last_sink_dropped) + tv.saturating_sub(last_tv_dropped);
            last_sink_dropped = sink_dropped;
            last_tv_dropped = tv;
            guard
                .bitrate
                .as_mut()
                .and_then(|c| c.tick(Duration::from_secs(1), congested))
        };
        if let Some(bps) = change {
            listener.on_bitrate_change(bps);
        }
    }
}
