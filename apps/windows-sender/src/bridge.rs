//! GPUI ⬌ Tokio 雙向橋接（規格書 4.2）。
//!
//! cast-core 跑在獨立執行緒的 tokio runtime；介面透過 flume channel
//! 送出 [`Command`]，並在 GPUI 的 executor 上 `recv_async` 接收 [`Event`]。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use cast_core::casting::prepare_cast;
use cast_core::control::{ControlSession, SessionConfig, SessionEvent, SessionHandle};
use cast_core::discovery::{Browser, DiscoveredDevice, DiscoveryEvent};
use cast_core::media_server::MediaServer;
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState};
use cast_protocol::PROTOCOL_VERSION;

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
    let mut latency_tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            cmd = commands.recv_async() => {
                let Ok(cmd) = cmd else { break };
                match cmd {
                    Command::Connect(device) => {
                        if let Some(a) = active.take() {
                            a.handle.close(None);
                        }
                        active = connect(&device, &local, &events).await;
                    }
                    Command::Disconnect => {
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
                }
            }
            _ = latency_tick.tick() => {
                if let Some(a) = &active {
                    let _ = events.send(Event::Latency(a.handle.rtt_ms()));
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
                    // Phase 2：鏡像模式才需要處理。
                }
                Some(SessionEvent::Message(other)) => tracing::debug!(?other, "unhandled"),
                Some(SessionEvent::Closed(reason)) => {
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
