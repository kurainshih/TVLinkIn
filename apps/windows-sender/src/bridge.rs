//! GPUI ⬌ Tokio 雙向橋接（規格書 4.2）。
//!
//! cast-core 跑在獨立執行緒的 tokio runtime；介面透過 flume channel
//! 送出 [`Command`]，並在 GPUI 的 executor 上 `recv_async` 接收 [`Event`]。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cast_core::casting::prepare_cast;
use cast_core::control::{ControlSession, SessionConfig, SessionEvent, SessionHandle};
use cast_core::discovery::{Browser, DiscoveredDevice, DiscoveryEvent};
use cast_core::media_server::MediaServer;
use cast_core::mirror::MediaSink;
use cast_mirror::audio::AudioPacketizer;
use cast_mirror::pipeline::VideoPipeline;
use cast_mirror::scale::fit_size;
use cast_mirror::video::VideoConfig;
use cast_mirror::Clock;
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState, VideoCodec};
use cast_protocol::PROTOCOL_VERSION;

use crate::audio::{self, LoopbackAudio};
use crate::capture::{self, Capture, SourceId};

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
}

/// 鏡像中的即時數據（每秒一次）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MirrorStats {
    pub fps: f32,
    pub mbps: f32,
    pub encode_ms: f32,
    pub dropped: u64,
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
        audio: bool,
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
            rt.block_on(run(device_name, cmd_rx, ev_tx));
        })
        .expect("spawn core thread");
    Bridge {
        commands: cmd_tx,
        events: ev_rx,
    }
}

struct Active {
    handle: SessionHandle,
    receiver_addr: SocketAddr,
    events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
}

async fn run(
    device_name: String,
    commands: flume::Receiver<Command>,
    events: flume::Sender<Event>,
) {
    let local = PeerInfo {
        protocol_version: PROTOCOL_VERSION,
        device_id: uuid::Uuid::new_v4().to_string(),
        device_name,
        codecs: vec!["h264".into(), "hevc".into(), "opus".into()],
        max_res: String::new(),
    };

    // 掃描器要保持存活。
    let mut discovery = match Browser::start(None) {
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

    let mut active: Option<Active> = None;
    let mut mirror = MirrorState::Idle;
    let mut latency_tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            cmd = commands.recv_async() => {
                let Ok(cmd) = cmd else { break };
                match cmd {
                    Command::Connect(device) => {
                        mirror.end(&active, None, &events);
                        if let Some(a) = active.take() {
                            a.handle.close(None);
                        }
                        active = connect(&device, &local, &events).await;
                    }
                    Command::Disconnect => {
                        mirror.end(&active, Some("已中斷連線"), &events);
                        if let Some(a) = active.take() {
                            a.handle.close(None);
                            let _ = events.send(Event::Disconnected("已中斷連線".into()));
                        }
                        if let Some(m) = &media {
                            m.clear();
                        }
                    }
                    Command::Cast { video, subtitle } => {
                        let (Some(a), Some(m)) = (&active, &media) else {
                            let _ = events.send(Event::CastFailed("請先連線到電視".into()));
                            continue;
                        };
                        // 一次只推一部片：清掉先前登記的檔案。
                        m.clear();
                        match prepare_cast(m, &video, subtitle.as_deref(), a.receiver_addr.ip()) {
                            Ok(p) => {
                                a.handle.send(p.message);
                                let _ = events.send(Event::CastStarted { title: p.video.file_name });
                            }
                            Err(e) => {
                                let _ = events.send(Event::CastFailed(e.to_string()));
                            }
                        }
                    }
                    Command::Playback(action) => {
                        if let Some(a) = &active {
                            a.handle.send(ControlMessage::PlaybackCtrl(action));
                        }
                    }
                    Command::StartMirror(settings) => {
                        mirror.end(&active, None, &events);
                        match &active {
                            Some(a) => mirror = request_mirror(a, settings, &events),
                            None => { let _ = events.send(Event::MirrorFailed("請先連線到電視".into())); }
                        }
                    }
                    Command::StopMirror => mirror.end(&active, Some("已停止鏡像"), &events),
                    Command::MirrorBitrate(kbps) => {
                        if let MirrorState::Running(r) = &mut mirror {
                            r.pipeline.set_bitrate(kbps.saturating_mul(1000));
                        }
                    }
                }
            }
            _ = latency_tick.tick() => {
                if let Some(a) = &active {
                    let _ = events.send(Event::Latency(a.handle.rtt_ms()));
                }
                match &mut mirror {
                    MirrorState::Running(r) => {
                        if let Some(reason) = r.failure() {
                            mirror.end(&active, Some(reason), &events);
                        } else {
                            let _ = events.send(Event::MirrorStats(r.stats()));
                        }
                    }
                    MirrorState::Waiting(w) if w.since.elapsed() > Duration::from_secs(10) => {
                        mirror.fail(&active, "電視沒有回應鏡像請求", &events);
                    }
                    _ => {}
                }
            }
            ev = next_discovery(&mut discovery) => match ev {
                Some(DiscoveryEvent::Found(d)) => { let _ = events.send(Event::DeviceFound(d)); }
                Some(DiscoveryEvent::Lost { fullname }) => { let _ = events.send(Event::DeviceLost { fullname }); }
                None => discovery = None,
            },
            ev = next_session(&mut active) => match ev {
                Some(SessionEvent::Message(ControlMessage::PlaybackStatus { state, position_ms, duration_ms, volume })) => {
                    let _ = events.send(Event::Status { state, position_ms, duration_ms, volume });
                }
                Some(SessionEvent::Message(ControlMessage::RequestIdr)) => {
                    if let MirrorState::Running(r) = &mirror {
                        r.pipeline.request_keyframe();
                    }
                }
                Some(SessionEvent::Message(ControlMessage::MirrorReady { media_port })) => {
                    let waiting = match std::mem::replace(&mut mirror, MirrorState::Idle) {
                        MirrorState::Waiting(w) => Some(w),
                        other => { mirror = other; None }
                    };
                    if let (Some(w), Some(a)) = (waiting, &active) {
                        let addr = SocketAddr::new(a.receiver_addr.ip(), media_port);
                        match start_running(w, addr).await {
                            Ok((running, started)) => {
                                let _ = events.send(started);
                                mirror = MirrorState::Running(running);
                            }
                            Err(e) => {
                                a.handle.send(ControlMessage::StopMirror { reason: Some(e.clone()) });
                                let _ = events.send(Event::MirrorFailed(e));
                            }
                        }
                    }
                }
                Some(SessionEvent::Message(ControlMessage::StopMirror { reason })) => {
                    if !matches!(mirror, MirrorState::Idle) {
                        tracing::info!(?reason, "receiver stopped mirroring");
                        mirror.close();
                        let _ = events.send(Event::MirrorStopped("電視端結束了鏡像".into()));
                    }
                }
                Some(SessionEvent::Message(other)) => tracing::debug!(?other, "unhandled"),
                Some(SessionEvent::Closed(reason)) => {
                    if !matches!(mirror, MirrorState::Idle) {
                        mirror.close();
                        let _ = events.send(Event::MirrorStopped("與電視的連線中斷".into()));
                    }
                    active = None;
                    if let Some(m) = &media { m.clear(); }
                    let _ = events.send(Event::Disconnected(format!("{reason:?}")));
                }
                None => active = None,
            },
        }
    }
}

async fn next_discovery(
    d: &mut Option<(
        Browser,
        tokio::sync::mpsc::UnboundedReceiver<DiscoveryEvent>,
    )>,
) -> Option<DiscoveryEvent> {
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

async fn connect(
    device: &DiscoveredDevice,
    local: &PeerInfo,
    events: &flume::Sender<Event>,
) -> Option<Active> {
    let _ = events.send(Event::Connecting {
        name: device.txt.name.clone(),
    });
    let Some(ip) = device.preferred_addr() else {
        let _ = events.send(Event::ConnectFailed("電視沒有可用的位址".into()));
        return None;
    };
    let addr = SocketAddr::new(ip, device.port);
    let config = SessionConfig {
        // 電視端需要使用者按「允許」，交握等久一點。
        handshake_timeout: Duration::from_secs(35),
        ..SessionConfig::default()
    };
    match ControlSession::connect(addr, local.clone(), None, config).await {
        Ok(session) => {
            let name = session.peer().device_name.clone();
            let (handle, events_rx) = session.split();
            let _ = events.send(Event::Connected { name });
            Some(Active {
                handle,
                receiver_addr: addr,
                events: events_rx,
            })
        }
        Err(e) => {
            let _ = events.send(Event::ConnectFailed(e.to_string()));
            None
        }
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
    clock: Clock,
    packetizer: Option<AudioPacketizer>,
    since: Instant,
}

struct Running {
    pipeline: Arc<VideoPipeline>,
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
        if self.capture.as_ref().is_none_or(|c| c.is_finished()) {
            Some("鏡像的視窗已經關閉")
        } else if self.sink.is_closed() || self.pipeline.is_closed() {
            Some("傳送畫面的連線中斷")
        } else {
            None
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
    let (width, height) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
    let config = VideoConfig {
        width,
        height,
        fps: settings.fps,
        bitrate_bps: settings.bitrate_kbps.saturating_mul(1000),
    };
    let clock = Clock::start();
    let packetizer = if settings.audio {
        match audio::probe() {
            Ok(f) => Some(f.packetizer(clock)),
            Err(e) => {
                // 沒有聲音也能鏡像畫面。
                tracing::warn!("loopback unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    a.handle.send(ControlMessage::StartMirror {
        width,
        height,
        fps: settings.fps,
        codec: VideoCodec::H264,
        bitrate_bps: u64::from(config.bitrate_bps),
        audio: packetizer.as_ref().map(|p| p.format()),
    });
    let _ = events.send(Event::MirrorPending);
    MirrorState::Waiting(Waiting {
        settings,
        config,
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
    let pipeline = Arc::new(
        VideoPipeline::start(w.config, sink.clone(), w.clock)
            .map_err(|e| format!("無法啟動編碼器：{e}"))?,
    );
    let capture = Capture::start(w.settings.source, pipeline.clone(), w.config.fps)?;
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
    let started = Event::MirrorStarted {
        width: w.config.width,
        height: w.config.height,
        fps: w.config.fps,
        audio: audio.is_some(),
    };
    Ok((
        Running {
            pipeline,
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
