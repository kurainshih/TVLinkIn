//! TVLinkIn 核心的 UniFFI 介面（規格書 2、4.4）。
//!
//! Phase 1 只提供 Android TV 接收端需要的 [`CastReceiver`]：
//! mDNS 廣播、接受發送端連線、把推流與遙控指令轉給 Kotlin、回報播放進度。
//! 手機發送端（Phase 3）與鏡像媒體通道（Phase 2）之後再加。
//!
//! 產生 Kotlin 綁定：
//! ```text
//! cargo build -p cast-ffi
//! cargo run -p cast-ffi --features bindgen --bin uniffi-bindgen -- \
//!     generate --library target/debug/libcast_ffi.so --language kotlin --out-dir <dir>
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cast_core::control::{
    ControlListener, IncomingConnection, SessionConfig, SessionEvent, SessionHandle,
};
use cast_core::discovery::Advertiser;
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState};
use cast_protocol::discovery::DeviceTxt;
use cast_protocol::PROTOCOL_VERSION;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

uniffi::setup_scaffolding!();

/// 等待電視端使用者回應連線請求的時間上限。
const CONNECTION_DECISION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CastError {
    #[error("network error: {message}")]
    Network { message: String },
    #[error("discovery error: {message}")]
    Discovery { message: String },
    #[error("receiver already shut down")]
    ShutDown,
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

/// 由 Kotlin 實作的事件回呼。所有方法都在背景執行緒呼叫，
/// 更新 UI 前請切回主執行緒。
#[uniffi::export(with_foreign)]
pub trait ReceiverListener: Send + Sync {
    /// 有發送端要求連線。請顯示「允許 / 拒絕」後呼叫
    /// [`CastReceiver::respond_connection`]；30 秒未回應視為拒絕。
    fn on_connection_request(&self, request_id: u64, sender: SenderInfo);
    fn on_connected(&self, sender: SenderInfo);
    /// 發送端要求播放影片（交給 Media3 / ExoPlayer）。
    fn on_cast_media(&self, request: CastRequest);
    fn on_remote_command(&self, command: RemoteCommand);
    fn on_disconnected(&self, reason: String);
}

struct State {
    pending: HashMap<u64, oneshot::Sender<bool>>,
    /// 目前服務中的發送端（連線請求編號, 把手）。
    active: Option<(u64, SessionHandle)>,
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
                    message: e.to_string(),
                })?,
            )
        } else {
            None
        };

        let (stop_tx, stop_rx) = oneshot::channel();
        let state = Arc::new(Mutex::new(State {
            pending: HashMap::new(),
            active: None,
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

    /// 回應 [`ReceiverListener::on_connection_request`]。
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

    /// 要求發送端補發關鍵幀（Phase 2 鏡像使用）。
    pub fn request_idr(&self) {
        if let Some((_, h)) = &self.lock().active {
            h.send(ControlMessage::RequestIdr);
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

fn net_err(e: impl std::fmt::Display) -> CastError {
    CastError::Network {
        message: e.to_string(),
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
            {
                let listener = listener.clone();
                let info = info.clone();
                // Kotlin 端可能在回呼裡做阻塞工作，放到 blocking 執行緒。
                let _ = tokio::task::spawn_blocking(move || {
                    listener.on_connection_request(request_id, info)
                })
                .await;
            }
            let accepted = matches!(
                tokio::time::timeout(CONNECTION_DECISION_TIMEOUT, rx).await,
                Ok(Ok(true))
            );
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending
                .remove(&request_id);
            if !accepted {
                let _ = incoming.reject(local, "not accepted on TV").await;
                return;
            }
            let token = uuid::Uuid::new_v4().to_string();
            let session = match incoming.accept(local, Some(token)).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(error = %e, "accept handshake failed");
                    return;
                }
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
                    SessionEvent::Message(other) => {
                        tracing::debug!(?other, "message not handled in phase 1")
                    }
                    SessionEvent::Closed(reason) => {
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.active.as_ref().is_some_and(|(id, _)| *id == request_id) {
                            st.active = None;
                        }
                        drop(st);
                        listener.on_disconnected(format!("{reason:?}"));
                        break;
                    }
                }
            }
        });
    }
}
