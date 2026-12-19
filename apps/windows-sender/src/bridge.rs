//! GPUI ⬌ Tokio 雙向橋接（規格書 4.2）。
//!
//! cast-core 跑在獨立執行緒的 tokio runtime；介面透過 flume channel
//! 送出 [`Command`]，並在 GPUI 的 executor 上 `recv_async` 接收 [`Event`]。

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cast_core::bitrate::BitrateController;
use cast_core::casting::prepare_cast;
use cast_core::control::{
    CloseReason, ControlError, ControlSession, PinRequest, SessionConfig, SessionEvent,
    SessionHandle,
};
use cast_core::discovery::{Browser, DiscoveredDevice, DiscoveryEvent};
use cast_core::media_server::MediaServer;
use cast_core::mirror::MediaSink;
use cast_mirror::audio::AudioPacketizer;
use cast_mirror::pipeline::VideoPipeline;
use cast_mirror::scale::fit_size;
use cast_mirror::video::{Encoder, VideoConfig};
use cast_mirror::Clock;
use cast_protocol::control::{
    AudioCodec, ControlMessage, PeerInfo, PlaybackAction, PlaybackState, VideoCodec,
};
use cast_protocol::PROTOCOL_VERSION;

use crate::audio::{self, LoopbackAudio};
use crate::capture::{self, Capture, SourceId};
use crate::hwenc;
use crate::opus_audio;
use crate::store::Store;

/// 斷線後嘗試重連多久（規格書 Phase 4「斷線自動重連」）。
const RECONNECT_FOR: Duration = Duration::from_secs(30);
/// 兩次重連嘗試的間隔。
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
/// 動態碼率的最低值。
const MIN_BITRATE_BPS: u32 = 1_500_000;

/// 鏡像設定（規格書 4.2「鏡像設定區」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorSettings {
    pub source: SourceId,
    /// 輸出的最大寬高；畫面依比例縮小，不會放大。
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 一併傳送電腦正在播放的聲音。
    pub audio: bool,
    /// 想用 HEVC（電視和顯示卡都支援時才會用）。
    pub hevc: bool,
    /// 優先用顯示卡硬體編碼。
    pub hardware: bool,
    /// 聲音用 Opus 壓縮（電視支援時才會用）。
    pub opus: bool,
}

/// 鏡像中的即時數據（每秒一次）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MirrorStats {
    pub fps: f32,
    pub mbps: f32,
    pub encode_ms: f32,
    pub dropped: u64,
    /// 目前實際使用的碼率（網路不好時會自動調低）。
    pub bitrate_kbps: u32,
}

/// 介面送給核心的指令。
#[derive(Debug)]
pub enum Command {
    Connect(DiscoveredDevice),
    Disconnect,
    Cast {
        video: PathBuf,
        subtitle: Option<PathBuf>,
    },
    Playback(PlaybackAction),
    StartMirror(MirrorSettings),
    StopMirror,
    /// 鏡像中調整碼率。
    MirrorBitrate(u32),
    /// 回覆 [`Event::PinRequired`]；`None` 表示取消。
    SubmitPin(Option<String>),
}

/// 核心回報給介面的事件。
#[derive(Debug, Clone)]
pub enum Event {
    DeviceFound(DiscoveredDevice),
    DeviceLost {
        fullname: String,
    },
    DiscoveryFailed(String),
    Connecting {
        name: String,
    },
    Connected {
        name: String,
    },
    ConnectFailed(String),
    /// 電視要求輸入畫面上的 4 位數 PIN。用 [`Command::SubmitPin`] 回覆。
    PinRequired {
        attempts_left: u8,
        retry: bool,
    },
    /// 斷線了，正在自動重連（鏡像會在連上後恢復）。
    Reconnecting {
        name: String,
    },
    Disconnected(String),
    CastStarted {
        title: String,
    },
    CastFailed(String),
    /// 與電視之間的來回延遲（每秒更新）。
    Latency(Option<u32>),
    Status {
        state: PlaybackState,
        position_ms: u64,
        duration_ms: Option<u64>,
        volume: u8,
    },
    /// 已送出鏡像請求，等電視準備好。
    MirrorPending,
    MirrorStarted {
        width: u32,
        height: u32,
        fps: u32,
        /// 有聲音時是聲音格式（「PCM」或「Opus」）。
        audio: Option<&'static str>,
        /// 實際使用的編碼器，例如「顯示卡編碼（NVIDIA NVENC H.264 Encoder MFT）」。
        encoder: String,
        /// 設定沒辦法照辦時的說明（例如 HEVC 改用 H.264）。
        note: Option<String>,
    },
    MirrorStats(MirrorStats),
    MirrorStopped(String),
    MirrorFailed(String),
}

pub struct Bridge {
    pub commands: flume::Sender<Command>,
    pub events: flume::Receiver<Event>,
}

/// 啟動背景執行緒與 tokio runtime。
pub fn start(device_name: String) -> Bridge {
    let store = Store::load();
    let (cmd_tx, cmd_rx) = flume::unbounded();
    let (ev_tx, ev_rx) = flume::unbounded();
    std::thread::Builder::new()
        .name("tvlinkin-core".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(run(device_name, store, cmd_rx, ev_tx));
        })
        .expect("spawn core thread");
    Bridge {
        commands: cmd_tx,
        events: ev_rx,
    }
}

struct Active {
    handle: SessionHandle,
    device: DiscoveredDevice,
    receiver_addr: SocketAddr,
    events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
}

/// 斷線後的自動重連狀態。
struct Reconnect {
    device: DiscoveredDevice,
    until: Instant,
    next_try: Instant,
    /// 斷線前正在鏡像的設定，連上後自動恢復。
    mirror: Option<MirrorSettings>,
}

type Discovery = Option<(
    Browser,
    tokio::sync::mpsc::UnboundedReceiver<DiscoveryEvent>,
)>;

struct Core {
    local: PeerInfo,
    store: Store,
    events: flume::Sender<Event>,
    media: Option<MediaServer>,
    active: Option<Active>,
    mirror: MirrorState,
    reconnect: Option<Reconnect>,
    /// 掃描到的電視（設備 ID → 最新資訊），重連時用來取得新位址。
    devices: HashMap<String, DiscoveredDevice>,
    /// 連線過程中收到、要等連線結束才處理的指令。
    backlog: VecDeque<Command>,
}

async fn run(
    device_name: String,
    store: Store,
    commands: flume::Receiver<Command>,
    events: flume::Sender<Event>,
) {
    let local = PeerInfo {
        protocol_version: PROTOCOL_VERSION,
        device_id: store.device_id.clone(),
        device_name,
        codecs: vec!["h264".into(), "hevc".into(), "opus".into()],
        max_res: String::new(),
    };

    // 掃描器要保持存活。
    let mut discovery: Discovery = match Browser::start(None) {
        Ok((browser, rx)) => Some((browser, rx)),
        Err(e) => {
            let _ = events.send(Event::DiscoveryFailed(e.to_string()));
            None
        }
    };

    let media = match MediaServer::start("0.0.0.0:0".parse().unwrap()).await {
        Ok(s) => Some(s),
        Err(e) => {
            let _ = events.send(Event::CastFailed(format!("無法啟動影片伺服器：{e}")));
            None
        }
    };

    let mut core = Core {
        local,
        store,
        events,
        media,
        active: None,
        mirror: MirrorState::Idle,
        reconnect: None,
        devices: HashMap::new(),
        backlog: VecDeque::new(),
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        if let Some(cmd) = core.backlog.pop_front() {
            core.command(cmd, &commands).await;
            continue;
        }
        tokio::select! {
            cmd = commands.recv_async() => {
                let Ok(cmd) = cmd else { break };
                core.command(cmd, &commands).await;
            }
            _ = tick.tick() => core.tick(&commands).await,
            ev = next_discovery(&mut discovery) => match ev {
                Some(DiscoveryEvent::Found(d)) => {
                    core.devices.insert(d.txt.id.clone(), d.clone());
                    let _ = core.events.send(Event::DeviceFound(d));
                }
                Some(DiscoveryEvent::Lost { fullname }) => {
                    let _ = core.events.send(Event::DeviceLost { fullname });
                }
                None => discovery = None,
            },
            ev = next_session(&mut core.active) => core.session_event(ev).await,
        }
    }
}

impl Core {
    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    async fn command(&mut self, cmd: Command, commands: &flume::Receiver<Command>) {
        match cmd {
            Command::Connect(device) => {
                self.reconnect = None;
                self.mirror.end(&self.active, None, &self.events);
                if let Some(a) = self.active.take() {
                    a.handle.close(None);
                }
                self.active = self.connect(device, commands).await;
            }
            Command::Disconnect => {
                self.mirror
                    .end(&self.active, Some("已中斷連線"), &self.events);
                let was_reconnecting = self.reconnect.take().is_some();
                if let Some(a) = self.active.take() {
                    a.handle.close(None);
                    self.emit(Event::Disconnected("已中斷連線".into()));
                } else if was_reconnecting {
                    self.emit(Event::Disconnected("已停止重新連線".into()));
                }
                if let Some(m) = &self.media {
                    m.clear();
                }
            }
            Command::Cast { video, subtitle } => {
                let (Some(a), Some(m)) = (&self.active, &self.media) else {
                    self.emit(Event::CastFailed("請先連線到電視".into()));
                    return;
                };
                // 一次只推一部片：清掉先前登記的檔案。
                m.clear();
                match prepare_cast(m, &video, subtitle.as_deref(), a.receiver_addr.ip()) {
                    Ok(p) => {
                        a.handle.send(p.message);
                        self.emit(Event::CastStarted {
                            title: p.video.file_name,
                        });
                    }
                    Err(e) => self.emit(Event::CastFailed(e.to_string())),
                }
            }
            Command::Playback(action) => {
                if let Some(a) = &self.active {
                    a.handle.send(ControlMessage::PlaybackCtrl(action));
                }
            }
            Command::StartMirror(settings) => {
                self.mirror.end(&self.active, None, &self.events);
                match &self.active {
                    Some(a) => self.mirror = request_mirror(a, settings, &self.events),
                    None => self.emit(Event::MirrorFailed("請先連線到電視".into())),
                }
            }
            Command::StopMirror => {
                if let Some(r) = &mut self.reconnect {
                    r.mirror = None;
                }
                self.mirror
                    .end(&self.active, Some("已停止鏡像"), &self.events)
            }
            Command::MirrorBitrate(kbps) => {
                if let MirrorState::Running(r) = &mut self.mirror {
                    r.settings.bitrate_kbps = kbps;
                    let bps = r.bitrate.set_target(kbps.saturating_mul(1000));
                    r.pipeline.set_bitrate(bps);
                }
            }
            // 沒有在等 PIN 時收到，忽略。
            Command::SubmitPin(_) => {}
        }
    }

    /// 連線並完成配對。等電視「允許」或使用者輸入 PIN 的期間仍會處理介面指令。
    async fn connect(
        &mut self,
        device: DiscoveredDevice,
        commands: &flume::Receiver<Command>,
    ) -> Option<Active> {
        self.emit(Event::Connecting {
            name: device.txt.name.clone(),
        });
        let Some(ip) = device.preferred_addr() else {
            self.emit(Event::ConnectFailed("電視沒有可用的位址".into()));
            return None;
        };
        let addr = SocketAddr::new(ip, device.port);
        let token = self.store.token(&device.txt.id);
        let (pin_tx, mut pin_rx) = tokio::sync::mpsc::channel::<PinRequest>(1);
        let fut = ControlSession::connect_with_pin(
            addr,
            self.local.clone(),
            token.clone(),
            SessionConfig::default(),
            Some(pin_tx),
        );
        tokio::pin!(fut);
        let mut reply: Option<tokio::sync::oneshot::Sender<Option<String>>> = None;
        let result = loop {
            tokio::select! {
                res = &mut fut => break res,
                Some(req) = pin_rx.recv() => {
                    self.emit(Event::PinRequired { attempts_left: req.attempts_left, retry: req.retry });
                    reply = Some(req.reply);
                }
                cmd = commands.recv_async() => match cmd {
                    Ok(Command::SubmitPin(pin)) => {
                        if let Some(r) = reply.take() {
                            let _ = r.send(pin);
                        }
                    }
                    // 換一台或取消：放棄這次連線，交回主迴圈處理。
                    Ok(cmd @ (Command::Connect(_) | Command::Disconnect)) => {
                        self.backlog.push_back(cmd);
                        self.emit(Event::ConnectFailed("已取消".into()));
                        return None;
                    }
                    Ok(other) => self.backlog.push_back(other),
                    Err(_) => return None,
                },
            }
        };
        match result {
            Ok(session) => {
                // 電視發新的 Token 就更新；舊的不被接受時電視會重新配對。
                self.store
                    .set_token(&device.txt.id, session.token().map(str::to_string));
                let name = session.peer().device_name.clone();
                let (handle, events_rx) = session.split();
                self.emit(Event::Connected { name });
                Some(Active {
                    handle,
                    device,
                    receiver_addr: addr,
                    events: events_rx,
                })
            }
            Err(e) => {
                self.emit(Event::ConnectFailed(connect_error(&e)));
                None
            }
        }
    }

    async fn tick(&mut self, _commands: &flume::Receiver<Command>) {
        if let Some(a) = &self.active {
            self.emit(Event::Latency(a.handle.rtt_ms()));
        }
        match &mut self.mirror {
            MirrorState::Running(r) => {
                if let Some(reason) = r.failure() {
                    self.mirror.end(&self.active, Some(reason), &self.events);
                } else {
                    r.adapt_bitrate();
                    let stats = r.stats();
                    self.emit(Event::MirrorStats(stats));
                }
            }
            MirrorState::Waiting(w) if w.since.elapsed() > Duration::from_secs(10) => {
                self.mirror
                    .fail(&self.active, "電視沒有回應鏡像請求", &self.events);
            }
            _ => {}
        }
        self.try_reconnect().await;
    }

    async fn try_reconnect(&mut self) {
        let Some(r) = &mut self.reconnect else { return };
        let now = Instant::now();
        if now < r.next_try {
            return;
        }
        if now > r.until {
            self.reconnect = None;
            self.emit(Event::Disconnected(
                "連不回電視，請確認電視與電腦在同一個網路".into(),
            ));
            return;
        }
        r.next_try = now + RECONNECT_EVERY;
        // 位址可能換了（例如路由器重新分配 IP），用最新掃描到的資訊。
        let device = self
            .devices
            .get(&r.device.txt.id)
            .cloned()
            .unwrap_or_else(|| r.device.clone());
        let Some(ip) = device.preferred_addr() else {
            return;
        };
        let addr = SocketAddr::new(ip, device.port);
        let token = self.store.token(&device.txt.id);
        let config = SessionConfig {
            handshake_timeout: Duration::from_secs(3),
            ..SessionConfig::default()
        };
        // 重連不跳 PIN：Token 失效就停止，讓使用者自己重新連線。
        let attempt = tokio::time::timeout(
            Duration::from_secs(5),
            ControlSession::connect_with_pin(addr, self.local.clone(), token, config, None),
        )
        .await;
        match attempt {
            Ok(Ok(session)) => {
                let mirror = self.reconnect.take().and_then(|r| r.mirror);
                self.store
                    .set_token(&device.txt.id, session.token().map(str::to_string));
                let name = session.peer().device_name.clone();
                let (handle, events_rx) = session.split();
                self.emit(Event::Connected { name });
                let active = Active {
                    handle,
                    device,
                    receiver_addr: addr,
                    events: events_rx,
                };
                if let Some(settings) = mirror {
                    self.mirror = request_mirror(&active, settings, &self.events);
                }
                self.active = Some(active);
            }
            Ok(Err(e @ (ControlError::PinRequired | ControlError::Rejected(_)))) => {
                self.reconnect = None;
                self.store.set_token(&device.txt.id, None);
                self.emit(Event::Disconnected(connect_error(&e)));
            }
            Ok(Err(e)) => tracing::debug!(error = %e, "reconnect failed"),
            Err(_) => tracing::debug!("reconnect timed out"),
        }
    }

    async fn session_event(&mut self, ev: Option<SessionEvent>) {
        match ev {
            Some(SessionEvent::Message(ControlMessage::PlaybackStatus {
                state,
                position_ms,
                duration_ms,
                volume,
            })) => self.emit(Event::Status {
                state,
                position_ms,
                duration_ms,
                volume,
            }),
            Some(SessionEvent::Message(ControlMessage::RequestIdr)) => {
                if let MirrorState::Running(r) = &self.mirror {
                    r.pipeline.request_keyframe();
                }
            }
            Some(SessionEvent::Message(ControlMessage::MirrorFeedback { dropped_frames })) => {
                if let MirrorState::Running(r) = &mut self.mirror {
                    r.tv_dropped += u64::from(dropped_frames);
                }
            }
            Some(SessionEvent::Message(ControlMessage::MirrorReady { media_port })) => {
                let waiting = match std::mem::replace(&mut self.mirror, MirrorState::Idle) {
                    MirrorState::Waiting(w) => Some(w),
                    other => {
                        self.mirror = other;
                        None
                    }
                };
                if let (Some(w), Some(a)) = (waiting, &self.active) {
                    let addr = SocketAddr::new(a.receiver_addr.ip(), media_port);
                    match start_running(w, addr).await {
                        Ok((running, started)) => {
                            self.emit(started);
                            self.mirror = MirrorState::Running(running);
                        }
                        Err(e) => {
                            a.handle.send(ControlMessage::StopMirror {
                                reason: Some(e.clone()),
                            });
                            self.emit(Event::MirrorFailed(e));
                        }
                    }
                }
            }
            Some(SessionEvent::Message(ControlMessage::StopMirror { reason })) => {
                if !matches!(self.mirror, MirrorState::Idle) {
                    tracing::info!(?reason, "receiver stopped mirroring");
                    self.mirror.close();
                    self.emit(Event::MirrorStopped("電視端結束了鏡像".into()));
                }
            }
            Some(SessionEvent::Message(other)) => tracing::debug!(?other, "unhandled"),
            Some(SessionEvent::Closed(reason)) => {
                let mirror_settings = self.mirror.settings();
                self.mirror.close();
                let active = self.active.take();
                if let Some(m) = &self.media {
                    m.clear();
                }
                // 意外斷線（Wi-Fi 不穩、電視重開 App）：自動重連。電視主動說再見就不重連。
                let unexpected =
                    matches!(reason, CloseReason::HeartbeatTimeout | CloseReason::Io(_));
                match active {
                    Some(a) if unexpected => {
                        self.emit(Event::Reconnecting {
                            name: a.device.txt.name.clone(),
                        });
                        let now = Instant::now();
                        self.reconnect = Some(Reconnect {
                            device: a.device,
                            until: now + RECONNECT_FOR,
                            next_try: now + Duration::from_millis(500),
                            mirror: mirror_settings,
                        });
                    }
                    _ => {
                        if mirror_settings.is_some() {
                            self.emit(Event::MirrorStopped("與電視的連線中斷".into()));
                        }
                        self.emit(Event::Disconnected(close_reason(&reason)));
                    }
                }
            }
            None => self.active = None,
        }
    }
}

fn connect_error(e: &ControlError) -> String {
    match e {
        ControlError::PinRequired => "已取消輸入 PIN".into(),
        ControlError::Rejected(r) if r == "wrong PIN" => "PIN 錯誤次數太多，電視拒絕了連線".into(),
        ControlError::Rejected(_) => "電視拒絕了連線".into(),
        ControlError::HandshakeTimeout => "電視沒有回應（是否沒有按允許？）".into(),
        other => other.to_string(),
    }
}

fn close_reason(reason: &CloseReason) -> String {
    match reason {
        CloseReason::PeerBye(Some(r)) if r.contains("replaced") => "電視改連到另一台裝置".into(),
        CloseReason::PeerBye(_) => "電視結束了連線".into(),
        CloseReason::HeartbeatTimeout => "電視沒有回應".into(),
        CloseReason::Local => "已中斷連線".into(),
        CloseReason::Io(e) => format!("連線中斷：{e}"),
    }
}

async fn next_discovery(d: &mut Discovery) -> Option<DiscoveryEvent> {
    match d {
        Some((_, rx)) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_session(a: &mut Option<Active>) -> Option<SessionEvent> {
    match a {
        Some(a) => a.events.recv().await,
        None => std::future::pending().await,
    }
}

// ---- 鏡像（第二階段） ----

enum MirrorState {
    Idle,
    /// 已送 START_MIRROR，等 MIRROR_READY。
    Waiting(Waiting),
    Running(Running),
}

struct Waiting {
    settings: MirrorSettings,
    config: VideoConfig,
    encoder: Box<dyn Encoder>,
    encoder_name: String,
    note: Option<String>,
    hw_failed: Arc<AtomicBool>,
    clock: Clock,
    packetizer: Option<AudioPacketizer>,
    since: Instant,
}

struct Running {
    settings: MirrorSettings,
    pipeline: Arc<VideoPipeline>,
    /// 顯示卡 HEVC 編碼中途失敗（沒有軟體備援）。
    hw_failed: Arc<AtomicBool>,
    bitrate: BitrateController,
    /// 電視回報、還沒算進碼率控制的丟影格數。
    tv_dropped: u64,
    last_sink_dropped: u64,
    capture: Option<Capture>,
    audio: Option<LoopbackAudio>,
    sink: MediaSink,
    last_tick: Instant,
    last_frames: u64,
    last_bytes: u64,
}

impl Running {
    /// 需要結束鏡像的原因（來源消失或通道斷了）。
    fn failure(&self) -> Option<&'static str> {
        if self.hw_failed.load(Ordering::Relaxed) {
            Some("顯示卡的 HEVC 編碼器停止運作，請把編碼改成 H.264 再試一次")
        } else if self.capture.as_ref().is_none_or(|c| c.is_finished()) {
            Some("鏡像的視窗已經關閉")
        } else if self.sink.is_closed() || self.pipeline.is_closed() {
            Some("傳送畫面的連線中斷")
        } else {
            None
        }
    }

    /// 依丟包狀況調整碼率（規格書 3.3）。
    fn adapt_bitrate(&mut self) {
        let sink_dropped = self.sink.dropped_packets();
        let congested = sink_dropped.saturating_sub(self.last_sink_dropped) + self.tv_dropped;
        self.last_sink_dropped = sink_dropped;
        self.tv_dropped = 0;
        if let Some(bps) = self.bitrate.tick(Duration::from_secs(1), congested) {
            tracing::info!(kbps = bps / 1000, "adjusting bitrate");
            self.pipeline.set_bitrate(bps);
        }
    }

    fn stats(&mut self) -> MirrorStats {
        let now = Instant::now();
        let secs = now.duration_since(self.last_tick).as_secs_f32().max(0.001);
        let s = self.pipeline.stats();
        let bytes = self.sink.sent_bytes();
        let stats = MirrorStats {
            fps: (s.frames_encoded - self.last_frames) as f32 / secs,
            mbps: (bytes - self.last_bytes) as f32 * 8.0 / 1_000_000.0 / secs,
            encode_ms: s.last_encode_us as f32 / 1000.0,
            dropped: self.sink.dropped_packets(),
            bitrate_kbps: self.bitrate.current_bps() / 1000,
        };
        self.last_tick = now;
        self.last_frames = s.frames_encoded;
        self.last_bytes = bytes;
        stats
    }

    /// 停止擷取與編碼。擷取執行緒的 join 可能要一點時間，放到 blocking 執行緒做。
    fn shutdown(self) {
        tokio::task::spawn_blocking(move || {
            if let Some(c) = self.capture {
                c.stop();
            }
            if let Some(a) = self.audio {
                a.stop();
            }
            if let Ok(p) = Arc::try_unwrap(self.pipeline) {
                p.stop();
            }
        });
    }
}

impl MirrorState {
    /// 正在鏡像（或等電視準備）時的設定。
    fn settings(&self) -> Option<MirrorSettings> {
        match self {
            MirrorState::Idle => None,
            MirrorState::Waiting(w) => Some(w.settings),
            MirrorState::Running(r) => Some(r.settings),
        }
    }

    /// 不通知電視，只在本機收尾。
    fn close(&mut self) {
        if let MirrorState::Running(r) = std::mem::replace(self, MirrorState::Idle) {
            r.shutdown();
        }
    }

    /// 結束鏡像並通知電視；`reason` 有值時告訴介面。
    fn end(
        &mut self,
        active: &Option<Active>,
        reason: Option<&str>,
        events: &flume::Sender<Event>,
    ) {
        if matches!(self, MirrorState::Idle) {
            return;
        }
        self.close();
        if let Some(a) = active {
            a.handle.send(ControlMessage::StopMirror { reason: None });
        }
        if let Some(r) = reason {
            let _ = events.send(Event::MirrorStopped(r.to_string()));
        }
    }

    fn fail(&mut self, active: &Option<Active>, reason: &str, events: &flume::Sender<Event>) {
        self.close();
        if let Some(a) = active {
            a.handle.send(ControlMessage::StopMirror {
                reason: Some(reason.to_string()),
            });
        }
        let _ = events.send(Event::MirrorFailed(reason.to_string()));
    }
}

/// 選編碼器：想要 HEVC 而且電視、顯示卡都支援才用 HEVC，否則 H.264；
/// 顯示卡編碼不能用時改用 OpenH264。
type Picked = (Box<dyn Encoder>, String, VideoCodec, Option<String>);

fn pick_encoder(
    a: &Active,
    settings: &MirrorSettings,
    config: VideoConfig,
    hw_failed: &Arc<AtomicBool>,
) -> Result<Picked, String> {
    let mut note = None;
    if settings.hevc {
        let tv_hevc = a
            .device
            .txt
            .codecs
            .iter()
            .any(|c| c.eq_ignore_ascii_case("hevc"));
        if !tv_hevc {
            note = Some("這台電視不支援 HEVC，已改用 H.264".to_string());
        } else {
            match hwenc::create(config, VideoCodec::Hevc, true, hw_failed.clone()) {
                Ok((enc, name)) => return Ok((enc, name, VideoCodec::Hevc, None)),
                Err(e) => {
                    tracing::warn!("{e}");
                    note = Some("這台電腦的顯示卡不支援 HEVC 編碼，已改用 H.264".to_string());
                }
            }
        }
    }
    let (enc, name) = hwenc::create(
        config,
        VideoCodec::H264,
        settings.hardware,
        hw_failed.clone(),
    )
    .map_err(|e| format!("無法啟動編碼器：{e}"))?;
    if settings.hardware && !name.starts_with("顯示卡") && note.is_none() {
        note = Some("找不到可用的顯示卡編碼器，改用軟體編碼".to_string());
    }
    Ok((enc, name, VideoCodec::H264, note))
}

/// 改用 Opus 壓縮聲音；電視或取樣率不支援時照舊送 PCM，並回傳說明。
fn with_opus(a: &Active, p: AudioPacketizer) -> (AudioPacketizer, Option<String>) {
    let tv_opus = a
        .device
        .txt
        .codecs
        .iter()
        .any(|c| c.eq_ignore_ascii_case("opus"));
    if !tv_opus {
        return (p, Some("這台電視不支援 Opus，聲音改送 PCM".into()));
    }
    match opus_audio::create(p.sample_rate()) {
        Ok(enc) => (p.with_encoder(enc), None),
        Err(e) => {
            tracing::warn!("opus unavailable: {e}");
            (p, Some(format!("{e}，聲音改送 PCM")))
        }
    }
}

/// 送出 START_MIRROR（規格書 5.2）。
fn request_mirror(
    a: &Active,
    settings: MirrorSettings,
    events: &flume::Sender<Event>,
) -> MirrorState {
    let Some((src_w, src_h)) = capture::source_size(settings.source) else {
        let _ = events.send(Event::MirrorFailed(
            "找不到這個螢幕或視窗，請重新整理清單".into(),
        ));
        return MirrorState::Idle;
    };
    let mut settings = settings;
    let mut size_note = None;
    let tv_hevc = a
        .device
        .txt
        .codecs
        .iter()
        .any(|c| c.eq_ignore_ascii_case("hevc"));
    // 4K 要 HEVC；電視不支援時降到 1440p。
    if settings.max_width > 2560 && !(settings.hevc && tv_hevc) {
        settings.max_width = 2560;
        settings.max_height = 1440;
        size_note = Some("4K 需要 HEVC，這次改用 1440p".to_string());
    }
    let (width, height) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
    let config = VideoConfig {
        width,
        height,
        fps: settings.fps,
        bitrate_bps: settings.bitrate_kbps.saturating_mul(1000),
    };
    let clock = Clock::start();
    let mut audio_note = None;
    let packetizer = if settings.audio {
        match audio::probe() {
            Ok(f) => {
                let p = f.packetizer(clock);
                if settings.opus {
                    let (p, n) = with_opus(a, p);
                    audio_note = n;
                    Some(p)
                } else {
                    Some(p)
                }
            }
            Err(e) => {
                // 沒有聲音也能鏡像畫面。
                tracing::warn!("loopback unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    let hw_failed = Arc::new(AtomicBool::new(false));
    let (encoder, encoder_name, codec, note) = match pick_encoder(a, &settings, config, &hw_failed)
    {
        Ok(v) => v,
        Err(e) => {
            let _ = events.send(Event::MirrorFailed(e));
            return MirrorState::Idle;
        }
    };
    let notes: Vec<String> = [size_note, note, audio_note]
        .into_iter()
        .flatten()
        .collect();
    let note = (!notes.is_empty()).then(|| notes.join("；"));
    a.handle.send(ControlMessage::StartMirror {
        width,
        height,
        fps: settings.fps,
        codec,
        bitrate_bps: u64::from(config.bitrate_bps),
        audio: packetizer.as_ref().map(|p| p.format()),
    });
    let _ = events.send(Event::MirrorPending);
    MirrorState::Waiting(Waiting {
        settings,
        config,
        encoder,
        encoder_name,
        note,
        hw_failed,
        clock,
        packetizer,
        since: Instant::now(),
    })
}

/// 收到 MIRROR_READY：連上媒體埠，開始擷取與編碼。
async fn start_running(w: Waiting, addr: SocketAddr) -> Result<(Running, Event), String> {
    let sink = MediaSink::connect(addr)
        .await
        .map_err(|e| format!("無法連到電視的媒體埠：{e}"))?;
    let pipeline = Arc::new(VideoPipeline::with_encoder(
        w.config,
        w.encoder,
        sink.clone(),
        w.clock,
    ));
    let capture = Capture::start(w.settings.source, pipeline.clone(), w.config.fps)?;
    let audio_label = w.packetizer.as_ref().map(|p| match p.format().codec {
        AudioCodec::Opus => "Opus",
        AudioCodec::PcmS16le => "PCM",
    });
    let audio = match w.packetizer {
        Some(p) => match LoopbackAudio::start(p, sink.clone()) {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!("loopback failed: {e}");
                None
            }
        },
        None => None,
    };
    let target = w.config.bitrate_bps;
    let started = Event::MirrorStarted {
        width: w.config.width,
        height: w.config.height,
        fps: w.config.fps,
        audio: audio.as_ref().and(audio_label),
        encoder: w.encoder_name,
        note: w.note,
    };
    Ok((
        Running {
            settings: w.settings,
            pipeline,
            hw_failed: w.hw_failed,
            bitrate: BitrateController::new(target, MIN_BITRATE_BPS.min(target)),
            tv_dropped: 0,
            last_sink_dropped: 0,
            capture: Some(capture),
            audio,
            sink,
            last_tick: Instant::now(),
            last_frames: 0,
            last_bytes: 0,
        },
        started,
    ))
}
