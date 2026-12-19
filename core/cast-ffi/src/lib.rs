//! TVLinkIn 核心的 UniFFI 介面（規格書 2、4.4）。
//!
//! 提供 Android TV 接收端需要的 [`CastReceiver`]：
//! mDNS 廣播、接受發送端連線、把推流與遙控指令轉給 Kotlin、回報播放進度，
//! 以及即時鏡像（Phase 2）：收媒體通道的封包，讓 Kotlin 的解碼執行緒用
//! [`CastReceiver::next_video_frame`] / [`CastReceiver::next_audio_frame`] 取用。
//! 也提供手機發送端（Phase 3）用的 [`CastSender`]。
//!
//! 產生 Kotlin 綁定：
//! ```text
//! cargo build -p cast-ffi
//! cargo run -p cast-ffi --features bindgen --bin uniffi-bindgen -- \
//!     generate --library target/debug/libcast_ffi.so --language kotlin --out-dir <dir>
//! ```

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cast_core::control::{
    constant_time_eq, random_pin, ControlListener, IncomingConnection, PinOutcome, SessionConfig,
    SessionEvent, SessionHandle,
};
use cast_core::discovery::Advertiser;
use cast_core::media::MediaPacket;
use cast_core::mirror::MirrorListener;
use cast_protocol::control::{
    AudioCodec, ControlMessage, PeerInfo, PlaybackAction, PlaybackState, VideoCodec,
};
use cast_protocol::discovery::DeviceTxt;
use cast_protocol::media::StreamType;
use cast_protocol::PROTOCOL_VERSION;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

mod sender;
pub use sender::{CastSender, ConnectedTv, MirrorRequest, PlaybackInfo, SenderListener, TvDevice};

uniffi::setup_scaffolding!();

/// 等待電視端使用者回應連線請求的時間上限。
const CONNECTION_DECISION_TIMEOUT: Duration = Duration::from_secs(30);
/// 等發送端連上媒體通道的時間上限。
const MIRROR_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 解碼來不及時最多暫存幾個影像封包（60 fps 約半秒）。
const VIDEO_QUEUE: usize = 30;
/// 最多暫存幾個音訊封包（每包 10 ms，約半秒）。
const AUDIO_QUEUE: usize = 50;
/// 補關鍵幀要求的最短間隔。
const IDR_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// PIN 最多輸入幾次。
const PIN_ATTEMPTS: u8 = 3;
/// 每次等發送端輸入 PIN 的時間。
const PIN_WAIT: Duration = Duration::from_secs(60);
/// 回報丟影格給發送端的間隔。
const FEEDBACK_INTERVAL: Duration = Duration::from_secs(1);

/// 新發送端要怎麼取得同意（規格書 3.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PairingMode {
    /// 電視上跳出「允許 / 拒絕」。
    Confirm,
    /// 電視上顯示 4 位數 PIN，在發送端輸入。
    Pin,
}

/// 已配對過的發送端；帶著相同 Token 再連線時直接放行。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TrustedSender {
    pub device_id: String,
    pub device_name: String,
    pub token: String,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CastError {
    #[error("network error: {detail}")]
    Network { detail: String },
    #[error("discovery error: {detail}")]
    Discovery { detail: String },
    #[error("receiver already shut down")]
    ShutDown,
    /// 電視要求 PIN，但使用者取消輸入。
    #[error("the TV requires a PIN")]
    PinRequired,
    /// 電視拒絕連線（按了拒絕或 PIN 錯太多次）。
    #[error("rejected by TV: {reason}")]
    Rejected { reason: String },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ReceiverConfig {
    /// 設備唯一識別碼（UUID），應在 App 第一次啟動時產生並保存。
    pub device_id: String,
    /// 顯示名稱，例如「客廳 Android TV」。
    pub device_name: String,
    /// 支援的硬解格式，例如 `["h264", "hevc", "aac"]`。
    pub codecs: Vec<String>,
    /// 例如 `3840x2160@60`。
    pub max_res: String,
    /// 控制通道埠號；0 表示自動挑選。
    pub control_port: u16,
    /// 是否廣播 mDNS（測試時可關閉）。
    pub advertise: bool,
    pub pairing_mode: PairingMode,
    /// 已配對過的發送端（App 自己保存，啟動時帶進來）。
    pub trusted_senders: Vec<TrustedSender>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SenderInfo {
    pub device_id: String,
    pub device_name: String,
    /// `ip:port`
    pub address: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CastRequest {
    pub url: String,
    pub subtitle_url: Option<String>,
    pub title: String,
    pub duration_ms: Option<u64>,
    pub start_position_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum RemoteCommand {
    Play,
    Pause,
    Seek { position_ms: u64 },
    Stop,
    SetVolume { volume: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PlayerState {
    Idle,
    Buffering,
    Playing,
    Paused,
    Ended,
    Error,
}

impl From<PlaybackAction> for RemoteCommand {
    fn from(a: PlaybackAction) -> Self {
        match a {
            PlaybackAction::Play => Self::Play,
            PlaybackAction::Pause => Self::Pause,
            PlaybackAction::Seek { position_ms } => Self::Seek { position_ms },
            PlaybackAction::Stop => Self::Stop,
            PlaybackAction::SetVolume { volume } => Self::SetVolume {
                volume: volume.min(100),
            },
        }
    }
}

impl From<RemoteCommand> for PlaybackAction {
    fn from(c: RemoteCommand) -> Self {
        match c {
            RemoteCommand::Play => Self::Play,
            RemoteCommand::Pause => Self::Pause,
            RemoteCommand::Seek { position_ms } => Self::Seek { position_ms },
            RemoteCommand::Stop => Self::Stop,
            RemoteCommand::SetVolume { volume } => Self::SetVolume {
                volume: volume.min(100),
            },
        }
    }
}

impl From<PlaybackState> for PlayerState {
    fn from(s: PlaybackState) -> Self {
        match s {
            PlaybackState::Idle => Self::Idle,
            PlaybackState::Buffering => Self::Buffering,
            PlaybackState::Playing => Self::Playing,
            PlaybackState::Paused => Self::Paused,
            PlaybackState::Ended => Self::Ended,
            PlaybackState::Error => Self::Error,
        }
    }
}

impl From<PlayerState> for PlaybackState {
    fn from(s: PlayerState) -> Self {
        match s {
            PlayerState::Idle => Self::Idle,
            PlayerState::Buffering => Self::Buffering,
            PlayerState::Playing => Self::Playing,
            PlayerState::Paused => Self::Paused,
            PlayerState::Ended => Self::Ended,
            PlayerState::Error => Self::Error,
        }
    }
}

/// 鏡像參數（`START_MIRROR`）。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MirrorConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// MediaCodec 的 MIME，例如 `video/avc`。
    pub video_mime: String,
    pub bitrate_bps: u64,
    /// 沒有聲音時為 `None`。
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u8>,
    /// 音訊的 MediaCodec MIME：`audio/raw`（16-bit PCM）或 `audio/opus`。沒有聲音時為 `None`。
    pub audio_mime: Option<String>,
}

/// 音訊編碼對應的 MediaCodec MIME。
fn audio_mime(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::PcmS16le => "audio/raw",
        AudioCodec::Opus => "audio/opus",
    }
}

/// 一個影像或音訊封包。
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MediaFrame {
    /// 影像：Annex-B NAL（含起始碼）；音訊：交錯 16-bit little-endian PCM，或一個 Opus 封包。
    pub data: Vec<u8>,
    pub timestamp_us: u64,
    pub keyframe: bool,
    /// SPS/PPS，請用 `BUFFER_FLAG_CODEC_CONFIG` 送進解碼器。
    pub codec_config: bool,
}

/// 由 Kotlin 實作的事件回呼。所有方法都在背景執行緒呼叫，
/// 更新 UI 前請切回主執行緒。
#[uniffi::export(with_foreign)]
pub trait ReceiverListener: Send + Sync {
    /// 有發送端要求連線（配對模式為 [`PairingMode::Confirm`]）。請顯示「允許 / 拒絕」後呼叫
    /// [`CastReceiver::respond_connection`]；30 秒未回應視為拒絕。
    fn on_connection_request(&self, request_id: u64, sender: SenderInfo);
    /// 新的發送端要配對（配對模式為 [`PairingMode::Pin`]）。請在畫面上顯示 `pin`，
    /// 使用者可以呼叫 `respond_connection(request_id, false)` 取消。
    fn on_pin_pairing(&self, request_id: u64, sender: SenderInfo, pin: String);
    /// 連線請求已經結束（不論成功、拒絕或逾時），請收起確認框或 PIN 畫面。
    fn on_request_finished(&self, request_id: u64);
    /// 新的發送端配對成功。請把它加進信任清單並保存，下次帶進 `trusted_senders`。
    fn on_paired(&self, sender: TrustedSender);
    fn on_connected(&self, sender: SenderInfo);
    /// 發送端要求播放影片（交給 Media3 / ExoPlayer）。
    fn on_cast_media(&self, request: CastRequest);
    fn on_remote_command(&self, command: RemoteCommand);
    /// 發送端開始鏡像。請建立解碼器，並開兩個執行緒分別呼叫
    /// [`CastReceiver::next_video_frame`] 與 [`CastReceiver::next_audio_frame`]。
    fn on_mirror_start(&self, config: MirrorConfig);
    /// 鏡像結束（發送端停止或斷線）。電視端自己呼叫 [`CastReceiver::stop_mirror`] 時不會觸發。
    fn on_mirror_stop(&self, reason: String);
    fn on_disconnected(&self, reason: String);
}

/// 一次鏡像的接收端狀態。
struct MirrorSlot {
    id: u64,
    /// 所屬的連線（連線請求編號）。
    session: u64,
    video: Arc<Mutex<Receiver<MediaFrame>>>,
    audio: Arc<Mutex<Receiver<MediaFrame>>>,
    task: tokio::task::AbortHandle,
}

struct State {
    pending: HashMap<u64, oneshot::Sender<bool>>,
    pairing_mode: PairingMode,
    trusted: Vec<TrustedSender>,
    /// 目前服務中的發送端（連線請求編號, 把手）。
    active: Option<(u64, SessionHandle)>,
    mirror: Option<MirrorSlot>,
    advertiser: Option<Advertiser>,
    shutdown: Option<oneshot::Sender<()>>,
}

/// Android TV 接收端核心。
#[derive(uniffi::Object)]
pub struct CastReceiver {
    /// 持有執行期，背景任務才會持續運作。
    _runtime: Runtime,
    control_port: u16,
    state: Arc<Mutex<State>>,
}

#[uniffi::export]
impl CastReceiver {
    /// 開始監聽控制通道並廣播 mDNS。
    #[uniffi::constructor]
    pub fn new(
        config: ReceiverConfig,
        listener: Arc<dyn ReceiverListener>,
    ) -> Result<Arc<Self>, CastError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lancast-rt")
            .enable_all()
            .build()
            .map_err(net_err)?;

        let control = runtime
            .block_on(ControlListener::bind(
                ("0.0.0.0", config.control_port),
                SessionConfig::default(),
            ))
            .map_err(net_err)?;
        let control_port = control.local_addr().map_err(net_err)?.port();

        let local = PeerInfo {
            protocol_version: PROTOCOL_VERSION,
            device_id: config.device_id.clone(),
            device_name: config.device_name.clone(),
            codecs: config.codecs.clone(),
            max_res: config.max_res.clone(),
        };

        let pairing_mode = config.pairing_mode;
        let trusted = config.trusted_senders;
        let advertiser = if config.advertise {
            let txt = DeviceTxt {
                id: config.device_id,
                name: config.device_name,
                ver: PROTOCOL_VERSION,
                codecs: config.codecs,
                max_res: config.max_res,
            };
            Some(
                Advertiser::start(&txt, control_port).map_err(|e| CastError::Discovery {
                    detail: e.to_string(),
                })?,
            )
        } else {
            None
        };

        let (stop_tx, stop_rx) = oneshot::channel();
        let state = Arc::new(Mutex::new(State {
            pending: HashMap::new(),
            pairing_mode,
            trusted,
            active: None,
            mirror: None,
            advertiser,
            shutdown: Some(stop_tx),
        }));

        runtime.spawn(accept_loop(
            control,
            local,
            listener,
            state.clone(),
            stop_rx,
        ));

        Ok(Arc::new(Self {
            _runtime: runtime,
            control_port,
            state,
        }))
    }

    /// 實際使用中的控制通道埠號。
    pub fn control_port(&self) -> u16 {
        self.control_port
    }

    /// 改變之後新連線的配對方式（設定頁）。
    pub fn set_pairing_mode(&self, mode: PairingMode) {
        self.lock().pairing_mode = mode;
    }

    /// 更新信任清單（例如設定頁「清除已配對裝置」後傳空清單）。
    pub fn set_trusted_senders(&self, senders: Vec<TrustedSender>) {
        self.lock().trusted = senders;
    }

    /// 回應 [`ReceiverListener::on_connection_request`]，或取消 PIN 配對（`accept = false`）。
    pub fn respond_connection(&self, request_id: u64, accept: bool) {
        if let Some(tx) = self.lock().pending.remove(&request_id) {
            let _ = tx.send(accept);
        }
    }

    /// 回報播放進度給發送端（建議每秒一次，以及狀態改變時）。
    pub fn report_status(
        &self,
        state: PlayerState,
        position_ms: u64,
        duration_ms: Option<u64>,
        volume: u8,
    ) {
        if let Some((_, h)) = &self.lock().active {
            h.send(ControlMessage::PlaybackStatus {
                state: state.into(),
                position_ms,
                duration_ms,
                volume: volume.min(100),
            });
        }
    }

    /// 要求發送端補發關鍵幀（例如解碼器出錯後重建時）。
    pub fn request_idr(&self) {
        if let Some((_, h)) = &self.lock().active {
            h.send(ControlMessage::RequestIdr);
        }
    }

    /// 取下一個影像封包；最多等 `timeout_ms`。逾時或鏡像已結束時回傳 `None`，
    /// 可用 [`Self::is_mirroring`] 分辨。
    pub fn next_video_frame(&self, timeout_ms: u32) -> Option<MediaFrame> {
        let rx = self.lock().mirror.as_ref()?.video.clone();
        recv(&rx, timeout_ms)
    }

    /// 取下一個音訊封包；用法同 [`Self::next_video_frame`]。
    pub fn next_audio_frame(&self, timeout_ms: u32) -> Option<MediaFrame> {
        let rx = self.lock().mirror.as_ref()?.audio.clone();
        recv(&rx, timeout_ms)
    }

    pub fn is_mirroring(&self) -> bool {
        self.lock().mirror.is_some()
    }

    /// 請發送端盡快送一張關鍵影格（例如電視端重建解碼器之後）。
    pub fn request_keyframe(&self) {
        let st = self.lock();
        if st.mirror.is_some() {
            if let Some((_, h)) = &st.active {
                h.send(ControlMessage::RequestIdr);
            }
        }
    }

    /// 電視端主動結束鏡像（例如使用者按返回鍵），會通知發送端。
    /// 不會再呼叫 `on_mirror_stop`，由呼叫端自己收尾。
    pub fn stop_mirror(&self) {
        let mut st = self.lock();
        if let Some(slot) = st.mirror.take() {
            slot.task.abort();
            if let Some((_, h)) = &st.active {
                h.send(ControlMessage::StopMirror {
                    reason: Some("stopped on TV".into()),
                });
            }
        }
    }

    /// 中斷目前的發送端連線。
    pub fn disconnect(&self) {
        if let Some((_, h)) = self.lock().active.take() {
            h.close(Some("receiver disconnected".into()));
        }
    }

    /// 停止監聽與廣播。之後這個物件就不能再用了。
    pub fn shutdown(&self) {
        let mut st = self.lock();
        if let Some(slot) = st.mirror.take() {
            slot.task.abort();
        }
        if let Some((_, h)) = st.active.take() {
            h.close(Some("receiver shutting down".into()));
        }
        st.pending.clear();
        st.advertiser = None;
        if let Some(tx) = st.shutdown.take() {
            let _ = tx.send(());
        }
    }

    pub fn is_running(&self) -> bool {
        self.lock().shutdown.is_some()
    }
}

impl CastReceiver {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for CastReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn recv(rx: &Mutex<Receiver<MediaFrame>>, timeout_ms: u32) -> Option<MediaFrame> {
    let rx = rx.lock().unwrap_or_else(|e| e.into_inner());
    rx.recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
        .ok()
}

pub(crate) fn net_err(e: impl std::fmt::Display) -> CastError {
    CastError::Network {
        detail: e.to_string(),
    }
}

fn sender_info(inc: &IncomingConnection) -> SenderInfo {
    SenderInfo {
        device_id: inc.peer().device_id.clone(),
        device_name: inc.peer().device_name.clone(),
        address: inc.peer_addr().map(|a| a.to_string()).unwrap_or_default(),
    }
}

async fn accept_loop(
    control: ControlListener,
    local: PeerInfo,
    listener: Arc<dyn ReceiverListener>,
    state: Arc<Mutex<State>>,
    mut stop: oneshot::Receiver<()>,
) {
    let next_id = AtomicU64::new(1);
    let mirror_ids = Arc::new(AtomicU64::new(1));
    loop {
        let incoming = tokio::select! {
            res = control.accept() => match res {
                Ok(inc) => inc,
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            _ = &mut stop => return,
        };

        let request_id = next_id.fetch_add(1, Ordering::Relaxed);
        let info = sender_info(&incoming);
        let sender_addr = incoming.peer_addr().ok();
        let mirror_ids = mirror_ids.clone();
        let (tx, rx) = oneshot::channel();
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .insert(request_id, tx);

        let listener = listener.clone();
        let state = state.clone();
        let local = local.clone();
        tokio::spawn(async move {
            let Some(session) = authorize(
                incoming,
                request_id,
                info.clone(),
                rx,
                &local,
                &listener,
                &state,
            )
            .await
            else {
                return;
            };
            let (handle, mut events) = session.split();
            // 電視一次只服務一個發送端：新的連線取代舊的。
            let previous = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active
                .replace((request_id, handle));
            if let Some((_, prev)) = previous {
                prev.close(Some("replaced by another sender".into()));
            }
            listener.on_connected(info);

            while let Some(ev) = events.recv().await {
                match ev {
                    SessionEvent::Message(ControlMessage::CastMedia {
                        url,
                        subtitle_url,
                        title,
                        duration_ms,
                        start_position_ms,
                    }) => listener.on_cast_media(CastRequest {
                        url,
                        subtitle_url,
                        title,
                        duration_ms,
                        start_position_ms,
                    }),
                    SessionEvent::Message(ControlMessage::PlaybackCtrl(action)) => {
                        listener.on_remote_command(action.into())
                    }
                    SessionEvent::Message(ControlMessage::StartMirror {
                        width,
                        height,
                        fps,
                        codec,
                        bitrate_bps,
                        audio,
                    }) => {
                        let config = MirrorConfig {
                            width,
                            height,
                            fps,
                            video_mime: match codec {
                                VideoCodec::H264 => "video/avc".into(),
                                VideoCodec::Hevc => "video/hevc".into(),
                            },
                            bitrate_bps,
                            audio_sample_rate: audio.map(|a| a.sample_rate),
                            audio_channels: audio.map(|a| a.channels),
                            audio_mime: audio.map(|a| audio_mime(a.codec).into()),
                        };
                        start_mirror(
                            &state,
                            &listener,
                            request_id,
                            sender_addr,
                            config,
                            &mirror_ids,
                        )
                        .await;
                    }
                    SessionEvent::Message(ControlMessage::StopMirror { reason }) => {
                        if end_mirror(&state, |m| m.session == request_id) {
                            listener.on_mirror_stop(reason.unwrap_or_else(|| "stopped".into()));
                        }
                    }
                    SessionEvent::Message(other) => {
                        tracing::debug!(?other, "message not handled")
                    }
                    SessionEvent::Closed(reason) => {
                        let ended = end_mirror(&state, |m| m.session == request_id);
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.active.as_ref().is_some_and(|(id, _)| *id == request_id) {
                            st.active = None;
                        }
                        drop(st);
                        if ended {
                            listener.on_mirror_stop("sender disconnected".into());
                        }
                        listener.on_disconnected(format!("{reason:?}"));
                        break;
                    }
                }
            }
        });
    }
}

type ListenerCall = Box<dyn FnOnce(&dyn ReceiverListener) + Send>;

/// 決定是否接受這個發送端：認得的 Token 直接放行，否則依配對模式按「允許」或輸入 PIN。
async fn authorize(
    mut incoming: IncomingConnection,
    request_id: u64,
    info: SenderInfo,
    cancel: oneshot::Receiver<bool>,
    local: &PeerInfo,
    listener: &Arc<dyn ReceiverListener>,
    state: &Arc<Mutex<State>>,
) -> Option<cast_core::control::ControlSession> {
    let remove_pending = || {
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .remove(&request_id);
    };
    let (mode, known) = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        let known = incoming.token().and_then(|t| {
            st.trusted
                .iter()
                .find(|s| s.device_id == info.device_id && constant_time_eq(&s.token, t))
                .map(|s| s.token.clone())
        });
        (st.pairing_mode, known)
    };
    if let Some(token) = known {
        remove_pending();
        return match incoming.accept(local.clone(), Some(token)).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(error = %e, "accept handshake failed");
                None
            }
        };
    }

    // Kotlin 端可能在回呼裡做阻塞工作，放到 blocking 執行緒。
    let call = |f: ListenerCall| {
        let listener = listener.clone();
        tokio::task::spawn_blocking(move || f(listener.as_ref()))
    };

    let accepted = match mode {
        PairingMode::Confirm => {
            let req_info = info.clone();
            let _ = call(Box::new(move |l| {
                l.on_connection_request(request_id, req_info)
            }))
            .await;
            matches!(
                tokio::time::timeout(CONNECTION_DECISION_TIMEOUT, cancel).await,
                Ok(Ok(true))
            )
        }
        PairingMode::Pin => {
            let pin = random_pin();
            let (req_info, shown) = (info.clone(), pin.clone());
            let _ = call(Box::new(move |l| {
                l.on_pin_pairing(request_id, req_info, shown)
            }))
            .await;
            tokio::select! {
                res = incoming.verify_pin(&pin, PIN_ATTEMPTS, PIN_WAIT) => {
                    matches!(res, Ok(PinOutcome::Matched))
                }
                // 電視上按了取消（或接收端關閉）。
                _ = cancel => false,
            }
        }
    };
    remove_pending();
    let _ = call(Box::new(move |l| l.on_request_finished(request_id))).await;

    if !accepted {
        let reason = match mode {
            PairingMode::Confirm => "not accepted on TV",
            PairingMode::Pin => "wrong PIN",
        };
        let _ = incoming.reject(local.clone(), reason).await;
        return None;
    }
    let token = uuid::Uuid::new_v4().to_string();
    let session = match incoming.accept(local.clone(), Some(token.clone())).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "accept handshake failed");
            return None;
        }
    };
    let trusted = TrustedSender {
        device_id: info.device_id,
        device_name: info.device_name,
        token,
    };
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.trusted.retain(|s| s.device_id != trusted.device_id);
        st.trusted.push(trusted.clone());
    }
    let _ = call(Box::new(move |l| l.on_paired(trusted))).await;
    Some(session)
}

/// 結束符合條件的鏡像；有結束任何東西時回傳 `true`。
fn end_mirror(state: &Mutex<State>, pred: impl Fn(&MirrorSlot) -> bool) -> bool {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.mirror.as_ref().is_some_and(&pred) {
        if let Some(slot) = st.mirror.take() {
            slot.task.abort();
        }
        true
    } else {
        false
    }
}

/// 處理 `START_MIRROR`：開媒體埠、回 `MIRROR_READY`、開始收封包。
async fn start_mirror(
    state: &Arc<Mutex<State>>,
    listener: &Arc<dyn ReceiverListener>,
    session: u64,
    sender_addr: Option<SocketAddr>,
    config: MirrorConfig,
    ids: &AtomicU64,
) {
    // 同一個發送端重新開始時，先結束舊的。
    if end_mirror(state, |_| true) {
        listener.on_mirror_stop("restarted".into());
    }
    let handle = {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        match &st.active {
            Some((id, h)) if *id == session => h.clone(),
            _ => return,
        }
    };
    let Some(sender_addr) = sender_addr else {
        handle.send(ControlMessage::StopMirror {
            reason: Some("unknown sender address".into()),
        });
        return;
    };
    let media = match MirrorListener::bind()
        .await
        .and_then(|l| Ok((l.port()?, l)))
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "cannot open media port");
            handle.send(ControlMessage::StopMirror {
                reason: Some(format!("cannot open media port: {e}")),
            });
            return;
        }
    };
    let (media_port, media) = media;

    let id = ids.fetch_add(1, Ordering::Relaxed);
    let (video_tx, video_rx) = mpsc::sync_channel(VIDEO_QUEUE);
    let (audio_tx, audio_rx) = mpsc::sync_channel(AUDIO_QUEUE);

    let task_state = state.clone();
    let task_listener = listener.clone();
    let task_handle = handle.clone();
    let task = tokio::spawn(async move {
        let reason = match media
            .accept_from(sender_addr.ip(), MIRROR_CONNECT_TIMEOUT)
            .await
        {
            Ok(mut source) => {
                let mut feeder = Feeder::new(video_tx, audio_tx, task_handle);
                loop {
                    match source.next().await {
                        Ok(Some(p)) => feeder.feed(p),
                        Ok(None) => break "media channel closed".to_string(),
                        Err(e) => break format!("media channel error: {e}"),
                    }
                }
            }
            Err(e) => format!("sender did not connect: {e}"),
        };
        tracing::info!(%reason, "mirror ended");
        if end_mirror(&task_state, |m| m.id == id) {
            task_listener.on_mirror_stop(reason);
        }
    });

    state.lock().unwrap_or_else(|e| e.into_inner()).mirror = Some(MirrorSlot {
        id,
        session,
        video: Arc::new(Mutex::new(video_rx)),
        audio: Arc::new(Mutex::new(audio_rx)),
        task: task.abort_handle(),
    });
    listener.on_mirror_start(config);
    handle.send(ControlMessage::MirrorReady { media_port });
}

/// 把封包分到影像與音訊佇列。解碼跟不上時丟掉影像並要求關鍵幀，
/// 在關鍵幀到之前的差分幀都丟掉（解了也是花的）。
struct Feeder {
    video: SyncSender<MediaFrame>,
    audio: SyncSender<MediaFrame>,
    control: SessionHandle,
    waiting_keyframe: bool,
    last_idr_request: Option<Instant>,
    /// 上次回報之後丟掉的影格數。
    dropped: u32,
    last_feedback: Instant,
}

impl Feeder {
    fn new(
        video: SyncSender<MediaFrame>,
        audio: SyncSender<MediaFrame>,
        control: SessionHandle,
    ) -> Self {
        Self {
            video,
            audio,
            control,
            waiting_keyframe: false,
            last_idr_request: None,
            dropped: 0,
            last_feedback: Instant::now(),
        }
    }

    fn feed(&mut self, p: MediaPacket) {
        let frame = MediaFrame {
            keyframe: p.flags & cast_protocol::media::FLAG_KEYFRAME != 0,
            codec_config: p.flags & cast_protocol::media::FLAG_CODEC_CONFIG != 0,
            timestamp_us: p.timestamp_us,
            data: p.payload,
        };
        match p.stream_type {
            StreamType::Audio => {
                // 音訊跟不上就丟，不影響畫面。
                let _ = self.audio.try_send(frame);
            }
            StreamType::Video => {
                self.report();
                if self.waiting_keyframe {
                    if frame.keyframe || frame.codec_config {
                        self.waiting_keyframe = false;
                    } else {
                        self.dropped += 1;
                        return;
                    }
                }
                match self.video.try_send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        self.dropped += 1;
                        self.waiting_keyframe = true;
                        self.request_idr();
                    }
                    Err(TrySendError::Disconnected(_)) => {}
                }
            }
        }
    }

    /// 定期告訴發送端丟了多少影格，讓它降碼率（規格書 3.3）。
    fn report(&mut self) {
        if self.dropped == 0 || self.last_feedback.elapsed() < FEEDBACK_INTERVAL {
            return;
        }
        self.control.send(ControlMessage::MirrorFeedback {
            dropped_frames: self.dropped,
        });
        self.dropped = 0;
        self.last_feedback = Instant::now();
    }

    fn request_idr(&mut self) {
        if self
            .last_idr_request
            .is_some_and(|t| t.elapsed() < IDR_REQUEST_INTERVAL)
        {
            return;
        }
        self.last_idr_request = Some(Instant::now());
        self.control.send(ControlMessage::RequestIdr);
    }
}
