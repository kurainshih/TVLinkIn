//! `lancast`：在終端機測試 TVLinkIn 核心的開發工具。
//!
//! ```text
//! lancast scan                       # 掃描區網內的接收端
//! lancast receive --name "測試電視"   # 假裝成電視（印出收到的指令、模擬播放進度）
//! lancast cast movie.mkv --sub movie.srt [--to 名稱或ID | --addr 192.168.1.20:47000]
//! ```

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use cast_core::casting::prepare_cast;
use cast_core::control::{ControlListener, ControlSession, SessionConfig, SessionEvent};
use cast_core::discovery::{Advertiser, Browser, DiscoveredDevice, DiscoveryEvent};
use cast_core::media_server::MediaServer;
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState};
use cast_protocol::discovery::DeviceTxt;
use cast_protocol::PROTOCOL_VERSION;
use clap::{Parser, Subcommand};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Parser)]
#[command(name = "lancast", about = "TVLinkIn developer CLI")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 掃描區網內的接收端。
    Scan {
        #[arg(long, default_value_t = 5)]
        secs: u64,
    },
    /// 模擬電視接收端。
    Receive {
        #[arg(long, default_value = "TVLinkIn 測試接收端")]
        name: String,
        /// 控制通道埠號，0 表示自動。
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// 不廣播 mDNS（只用 --addr 連線測試）。
        #[arg(long)]
        no_mdns: bool,
    },
    /// 推送本地影片並進入遙控模式。
    Cast {
        file: PathBuf,
        /// 外掛字幕（SRT / ASS）。
        #[arg(long)]
        sub: Option<PathBuf>,
        /// 以名稱或 ID 指定接收端（預設為第一個找到的）。
        #[arg(long)]
        to: Option<String>,
        /// 直接指定接收端位址，略過 mDNS。
        #[arg(long)]
        addr: Option<SocketAddr>,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    match Cli::parse().cmd {
        Cmd::Scan { secs } => scan(secs).await,
        Cmd::Receive {
            name,
            port,
            no_mdns,
        } => receive(name, port, no_mdns).await,
        Cmd::Cast {
            file,
            sub,
            to,
            addr,
        } => cast(file, sub, to, addr).await,
    }
}

fn local_peer(name: &str) -> PeerInfo {
    PeerInfo {
        protocol_version: PROTOCOL_VERSION,
        device_id: uuid::Uuid::new_v4().to_string(),
        device_name: name.to_string(),
        codecs: vec!["h264".into(), "hevc".into(), "aac".into(), "opus".into()],
        max_res: "3840x2160@60".into(),
    }
}

async fn scan(secs: u64) -> Result<(), Box<dyn std::error::Error>> {
    let (_browser, mut rx) = Browser::start(None)?;
    println!("掃描 {secs} 秒…");
    let deadline = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(DiscoveryEvent::Found(d)) => print_device(&d),
                Some(DiscoveryEvent::Lost { fullname }) => println!("- 離線：{fullname}"),
                None => break,
            },
            _ = &mut deadline => break,
        }
    }
    Ok(())
}

fn print_device(d: &DiscoveredDevice) {
    println!(
        "+ {}  id={}  位址={:?}  埠={}  ver={}  codecs={}  max_res={}",
        d.txt.name,
        d.txt.id,
        d.addresses,
        d.port,
        d.txt.ver,
        d.txt.codecs.join(","),
        d.txt.max_res
    );
}

async fn receive(name: String, port: u16, no_mdns: bool) -> Result<(), Box<dyn std::error::Error>> {
    let me = local_peer(&name);
    let listener = ControlListener::bind(("0.0.0.0", port), SessionConfig::default()).await?;
    let port = listener.local_addr()?.port();
    let _ad = if no_mdns {
        None
    } else {
        Some(Advertiser::start(
            &DeviceTxt {
                id: me.device_id.clone(),
                name: name.clone(),
                ver: PROTOCOL_VERSION,
                codecs: me.codecs.clone(),
                max_res: me.max_res.clone(),
            },
            port,
        )?)
    };
    println!("接收端「{name}」在控制埠 {port} 等待連線（Ctrl+C 結束）");

    loop {
        let incoming = tokio::select! {
            inc = listener.accept() => inc?,
            _ = tokio::signal::ctrl_c() => return Ok(()),
        };
        println!(
            "連線請求：{}（{}）",
            incoming.peer().device_name,
            incoming.peer_addr()?
        );
        // 模擬電視的「允許」：測試工具一律接受。
        let session = incoming
            .accept(me.clone(), Some(uuid::Uuid::new_v4().to_string()))
            .await?;
        run_fake_player(session).await;
    }
}

/// 模擬播放器狀態：每秒回報一次進度。
async fn run_fake_player(session: ControlSession) {
    let (handle, mut events) = session.split();
    let mut state = PlaybackState::Idle;
    let mut position_ms: u64 = 0;
    let mut volume: u8 = 50;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let report = |state, position_ms, volume| {
        handle.send(ControlMessage::PlaybackStatus {
            state,
            position_ms,
            duration_ms: None,
            volume,
        });
    };
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(SessionEvent::Message(ControlMessage::CastMedia { url, subtitle_url, title, start_position_ms, .. })) => {
                    println!("▶ 播放「{title}」\n  影片：{url}");
                    if let Some(s) = subtitle_url {
                        println!("  字幕：{s}");
                    }
                    state = PlaybackState::Playing;
                    position_ms = start_position_ms;
                    report(state, position_ms, volume);
                }
                Some(SessionEvent::Message(ControlMessage::PlaybackCtrl(action))) => {
                    println!("遙控：{action:?}");
                    match action {
                        PlaybackAction::Play => state = PlaybackState::Playing,
                        PlaybackAction::Pause => state = PlaybackState::Paused,
                        PlaybackAction::Seek { position_ms: p } => position_ms = p,
                        PlaybackAction::Stop => { state = PlaybackState::Idle; position_ms = 0; }
                        PlaybackAction::SetVolume { volume: v } => volume = v.min(100),
                    }
                    report(state, position_ms, volume);
                }
                Some(SessionEvent::Message(other)) => println!("收到：{other:?}"),
                Some(SessionEvent::Closed(reason)) => {
                    println!("連線結束：{reason:?}");
                    return;
                }
                None => return,
            },
            _ = tick.tick() => {
                if state == PlaybackState::Playing {
                    position_ms += 1000;
                    report(state, position_ms, volume);
                }
            }
        }
    }
}

async fn pick_receiver(to: Option<String>) -> Result<DiscoveredDevice, Box<dyn std::error::Error>> {
    let (_browser, mut rx) = Browser::start(None)?;
    println!("尋找接收端…");
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = rx.recv().await {
            if let DiscoveryEvent::Found(d) = ev {
                let matches = to
                    .as_deref()
                    .is_none_or(|t| d.txt.id == t || d.txt.name == t);
                if matches {
                    return Some(d);
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    found.ok_or_else(|| "10 秒內找不到接收端".into())
}

async fn cast(
    file: PathBuf,
    sub: Option<PathBuf>,
    to: Option<String>,
    addr: Option<SocketAddr>,
) -> Result<(), Box<dyn std::error::Error>> {
    let addr = match addr {
        Some(a) => a,
        None => {
            let d = pick_receiver(to).await?;
            print_device(&d);
            let ip = d.preferred_addr().ok_or("接收端沒有可用位址")?;
            SocketAddr::new(ip, d.port)
        }
    };

    let me = local_peer("lancast CLI");
    let mut session = ControlSession::connect(addr, me, None, SessionConfig::default()).await?;
    println!("已連線到「{}」", session.peer().device_name);

    let server = MediaServer::start("0.0.0.0:0".parse()?).await?;
    let prepared = prepare_cast(&server, &file, sub.as_deref(), addr.ip())?;
    println!(
        "影片網址：{}",
        prepared
            .video
            .url(cast_core::net::local_ip_for(addr.ip())?, server.port())
    );
    session.send(prepared.message.clone());

    println!("指令：play | pause | seek <秒> | vol <0-100> | stop | quit");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let mut parts = line.split_whitespace();
                let action = match (parts.next(), parts.next()) {
                    (Some("play"), _) => PlaybackAction::Play,
                    (Some("pause"), _) => PlaybackAction::Pause,
                    (Some("stop"), _) => PlaybackAction::Stop,
                    (Some("seek"), Some(s)) => match s.parse::<f64>() {
                        Ok(sec) if sec >= 0.0 => PlaybackAction::Seek { position_ms: (sec * 1000.0) as u64 },
                        _ => { println!("秒數格式不對"); continue; }
                    },
                    (Some("vol"), Some(v)) => match v.parse::<u8>() {
                        Ok(v) if v <= 100 => PlaybackAction::SetVolume { volume: v },
                        _ => { println!("音量要是 0 到 100"); continue; }
                    },
                    (Some("quit"), _) => break,
                    (None, _) => continue,
                    _ => { println!("看不懂這個指令"); continue; }
                };
                session.send(ControlMessage::PlaybackCtrl(action));
            }
            ev = session.next_event() => match ev {
                Some(SessionEvent::Message(ControlMessage::PlaybackStatus { state, position_ms, volume, .. })) => {
                    println!("[電視] {state:?} {:.1}s 音量 {volume}", position_ms as f64 / 1000.0);
                }
                Some(SessionEvent::Message(other)) => println!("[電視] {other:?}"),
                Some(SessionEvent::Closed(reason)) => { println!("連線結束：{reason:?}"); return Ok(()); }
                None => return Ok(()),
            },
        }
    }
    session.handle().close(None);
    // 讓 BYE 有機會送出。
    let _ = tokio::time::timeout(Duration::from_millis(500), session.next_event()).await;
    Ok(())
}
