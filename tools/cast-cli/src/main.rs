//! `lancast`：在終端機測試 TVLinkIn 核心的開發工具。
//!
//! ```text
//! lancast scan                       # 掃描區網內的接收端
//! lancast receive --name "測試電視"   # 假裝成電視（印出收到的指令、模擬播放進度）
//! lancast cast movie.mkv --sub movie.srt [--to 名稱或ID | --addr 192.168.1.20:47000]
//! lancast mirror [--to …| --addr …]  # 用測試畫面與測試音測試即時鏡像
//! ```

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cast_core::casting::prepare_cast;
use cast_core::control::{ControlListener, ControlSession, SessionConfig, SessionEvent};
use cast_core::discovery::{Advertiser, Browser, DiscoveredDevice, DiscoveryEvent};
use cast_core::media_server::MediaServer;
use cast_core::mirror::{MediaSink, MirrorListener};
use cast_mirror::audio::AudioPacketizer;
use cast_mirror::pattern::TestPattern;
use cast_mirror::pipeline::VideoPipeline;
use cast_mirror::video::VideoConfig;
use cast_mirror::Clock;
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState, VideoCodec};
use cast_protocol::discovery::DeviceTxt;
use cast_protocol::media::{StreamType, FLAG_KEYFRAME};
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
        /// 鏡像時把收到的 H.264 寫進這個檔案（可用 ffplay 播放）。
        #[arg(long)]
        dump: Option<PathBuf>,
        /// 模擬電視的 PIN 配對：在終端機顯示 4 位數 PIN，發送端要輸入。
        #[arg(long)]
        pin: bool,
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
    /// 用測試畫面（與 440Hz 測試音）測試即時鏡像。
    Mirror {
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        addr: Option<SocketAddr>,
        #[arg(long, default_value_t = 1280)]
        width: u32,
        #[arg(long, default_value_t = 720)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// 位元率（kbps）。
        #[arg(long, default_value_t = 4000)]
        kbps: u32,
        /// 傳送秒數，0 表示直到 Ctrl+C。
        #[arg(long, default_value_t = 0)]
        secs: u64,
        #[arg(long)]
        no_audio: bool,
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
            dump,
            pin,
        } => receive(name, port, no_mdns, dump, pin).await,
        Cmd::Cast {
            file,
            sub,
            to,
            addr,
        } => cast(file, sub, to, addr).await,
        Cmd::Mirror {
            to,
            addr,
            width,
            height,
            fps,
            kbps,
            secs,
            no_audio,
        } => {
            mirror(
                to,
                addr,
                VideoConfig {
                    width,
                    height,
                    fps,
                    bitrate_bps: kbps * 1000,
                },
                secs,
                !no_audio,
            )
            .await
        }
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

async fn receive(
    name: String,
    port: u16,
    no_mdns: bool,
    dump: Option<PathBuf>,
    pin: bool,
) -> Result<(), Box<dyn std::error::Error>> {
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
        let mut incoming = incoming;
        if pin {
            let code = cast_core::control::random_pin();
            println!("請在發送端輸入 PIN：{code}");
            let outcome = incoming
                .verify_pin(&code, 3, std::time::Duration::from_secs(60))
                .await;
            if !matches!(outcome, Ok(cast_core::control::PinOutcome::Matched)) {
                println!("PIN 配對失敗：{outcome:?}");
                let _ = incoming.reject(me.clone(), "wrong PIN").await;
                continue;
            }
            println!("PIN 正確");
        }
        // 模擬電視的「允許」：測試工具一律接受。
        let session = incoming
            .accept(me.clone(), Some(uuid::Uuid::new_v4().to_string()))
            .await?;
        run_fake_player(session, dump.clone()).await;
    }
}

/// 模擬播放器狀態：每秒回報一次進度。
async fn run_fake_player(session: ControlSession, dump: Option<PathBuf>) {
    let sender_ip = session.peer_addr().ip();
    let (handle, mut events) = session.split();
    let mut mirror: Option<tokio::task::JoinHandle<()>> = None;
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
                Some(SessionEvent::Message(ControlMessage::StartMirror { width, height, fps, codec, bitrate_bps, audio })) => {
                    println!("⧉ 開始鏡像 {width}x{height}@{fps} {codec:?} {} kbps，聲音：{audio:?}", bitrate_bps / 1000);
                    if let Some(old) = mirror.take() {
                        old.abort();
                    }
                    match MirrorListener::bind().await.and_then(|l| Ok((l.port()?, l))) {
                        Ok((media_port, listener)) => {
                            handle.send(ControlMessage::MirrorReady { media_port });
                            mirror = Some(tokio::spawn(count_mirror(listener, sender_ip, dump.clone())));
                        }
                        Err(e) => {
                            println!("無法開啟媒體埠：{e}");
                            handle.send(ControlMessage::StopMirror { reason: Some(e.to_string()) });
                        }
                    }
                }
                Some(SessionEvent::Message(ControlMessage::StopMirror { reason })) => {
                    println!("⧉ 發送端停止鏡像：{reason:?}");
                    if let Some(old) = mirror.take() {
                        old.abort();
                    }
                }
                Some(SessionEvent::Message(other)) => println!("收到：{other:?}"),
                Some(SessionEvent::Closed(reason)) => {
                    println!("連線結束：{reason:?}");
                    if let Some(old) = mirror.take() {
                        old.abort();
                    }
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

/// 連線到接收端；電視要求 PIN 時從終端機讀取。
async fn connect(
    addr: SocketAddr,
    me: PeerInfo,
) -> Result<ControlSession, cast_core::control::ControlError> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<cast_core::control::PinRequest>(1);
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            if req.retry {
                println!("PIN 不對，還可以試 {} 次", req.attempts_left);
            }
            println!("請輸入電視上顯示的 4 位數 PIN：");
            let line = tokio::task::spawn_blocking(|| {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s).ok().map(|_| s)
            })
            .await
            .ok()
            .flatten();
            let _ = req.reply.send(line.map(|l| l.trim().to_string()));
        }
    });
    ControlSession::connect_with_pin(addr, me, None, SessionConfig::default(), Some(tx)).await
}

async fn cast(
    file: PathBuf,
    sub: Option<PathBuf>,
    to: Option<String>,
    addr: Option<SocketAddr>,
) -> Result<(), Box<dyn std::error::Error>> {
    let addr = resolve_addr(to, addr).await?;

    let me = local_peer("lancast CLI");
    let mut session = connect(addr, me).await?;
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

/// 假電視的鏡像接收：每秒印出收到的影格數與流量。
async fn count_mirror(listener: MirrorListener, sender: IpAddr, dump: Option<PathBuf>) {
    use tokio::io::AsyncWriteExt;
    let mut source = match listener.accept_from(sender, Duration::from_secs(10)).await {
        Ok(s) => s,
        Err(e) => {
            println!("發送端沒有連上媒體通道：{e}");
            return;
        }
    };
    let mut file = match &dump {
        Some(p) => match tokio::fs::File::create(p).await {
            Ok(f) => Some(f),
            Err(e) => {
                println!("無法建立 {}：{e}", p.display());
                None
            }
        },
        None => None,
    };
    let (mut video, mut keys, mut audio, mut bytes) = (0u64, 0u64, 0u64, 0u64);
    let mut last = Instant::now();
    loop {
        match source.next().await {
            Ok(Some(packet)) => {
                bytes += packet.payload.len() as u64;
                match packet.stream_type {
                    StreamType::Video => {
                        video += 1;
                        if packet.flags & FLAG_KEYFRAME != 0 {
                            keys += 1;
                        }
                        if let Some(f) = file.as_mut() {
                            if let Err(e) = f.write_all(&packet.payload).await {
                                println!("寫檔失敗：{e}");
                                file = None;
                            }
                        }
                    }
                    StreamType::Audio => audio += 1,
                }
            }
            Ok(None) => {
                println!("鏡像結束：影像 {video} 包（關鍵影格 {keys}），聲音 {audio} 包");
                break;
            }
            Err(e) => {
                println!("媒體通道錯誤：{e}");
                break;
            }
        }
        if last.elapsed() >= Duration::from_secs(1) {
            println!(
                "  影像 {video} 包（關鍵影格 {keys}）、聲音 {audio} 包、{:.1} Mbit/s",
                bytes as f64 * 8.0 / 1_000_000.0 / last.elapsed().as_secs_f64()
            );
            bytes = 0;
            last = Instant::now();
        }
    }
    if let Some(mut f) = file {
        let _ = f.flush().await;
    }
}

async fn resolve_addr(
    to: Option<String>,
    addr: Option<SocketAddr>,
) -> Result<SocketAddr, Box<dyn std::error::Error>> {
    Ok(match addr {
        Some(a) => a,
        None => {
            let d = pick_receiver(to).await?;
            print_device(&d);
            let ip = d.preferred_addr().ok_or("接收端沒有可用位址")?;
            SocketAddr::new(ip, d.port)
        }
    })
}

async fn mirror(
    to: Option<String>,
    addr: Option<SocketAddr>,
    config: VideoConfig,
    secs: u64,
    with_audio: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let addr = resolve_addr(to, addr).await?;
    let mut session = connect(addr, local_peer("lancast CLI")).await?;
    println!("已連線到「{}」", session.peer().device_name);

    let clock = Clock::start();
    let audio_packetizer = with_audio.then(|| AudioPacketizer::new(48_000, 2, clock));
    session.send(ControlMessage::StartMirror {
        width: config.width,
        height: config.height,
        fps: config.fps,
        codec: VideoCodec::H264,
        bitrate_bps: config.bitrate_bps as u64,
        audio: audio_packetizer.as_ref().map(|a| a.format()),
    });
    let media_port = loop {
        match tokio::time::timeout(Duration::from_secs(10), session.next_event()).await {
            Ok(Some(SessionEvent::Message(ControlMessage::MirrorReady { media_port }))) => {
                break media_port
            }
            Ok(Some(SessionEvent::Message(ControlMessage::StopMirror { reason }))) => {
                return Err(format!("電視拒絕鏡像：{reason:?}").into())
            }
            Ok(Some(SessionEvent::Message(_))) => continue,
            Ok(Some(SessionEvent::Closed(reason))) => {
                return Err(format!("連線結束：{reason:?}").into())
            }
            Ok(None) => return Err("連線結束".into()),
            Err(_) => return Err("10 秒內沒有收到 MIRROR_READY".into()),
        }
    };
    let sink = MediaSink::connect(SocketAddr::new(addr.ip(), media_port)).await?;
    println!("媒體通道已連線（埠 {media_port}），Ctrl+C 結束");

    let pipeline = VideoPipeline::start(config, sink.clone(), clock)?;
    let stop = Arc::new(AtomicBool::new(false));

    // 測試畫面：依目標 FPS 產生。
    let frames = {
        let stop = stop.clone();
        let pipeline_frames = Arc::new(pipeline);
        let p = pipeline_frames.clone();
        let (w, h, fps) = (config.width, config.height, config.fps.max(1));
        let t = std::thread::spawn(move || {
            let mut pattern = TestPattern::new(w, h);
            let period = Duration::from_secs_f64(1.0 / fps as f64);
            let mut next = Instant::now();
            while !stop.load(Ordering::Relaxed) && !p.is_closed() {
                let frame = pattern.next_frame();
                p.submit_bgra(frame, w, h, w as usize * 4);
                next += period;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        });
        (t, pipeline_frames)
    };

    // 440Hz 測試音，每 10 ms 一包。
    let audio_thread = audio_packetizer.map(|mut packetizer| {
        let stop = stop.clone();
        let sink = sink.clone();
        std::thread::spawn(move || {
            let mut phase = 0f32;
            let step = 440.0 * std::f32::consts::TAU / 48_000.0;
            let mut buf = vec![0f32; 480 * 2];
            let mut next = Instant::now();
            while !stop.load(Ordering::Relaxed) && !sink.is_closed() {
                for pair in buf.chunks_mut(2) {
                    let v = phase.sin() * 0.2;
                    pair[0] = v;
                    pair[1] = v;
                    phase = (phase + step) % std::f32::consts::TAU;
                }
                packetizer.push_f32(&buf, &sink);
                next += Duration::from_millis(10);
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
    });

    let deadline = async {
        if secs == 0 {
            std::future::pending::<()>().await
        } else {
            tokio::time::sleep(Duration::from_secs(secs)).await
        }
    };
    tokio::pin!(deadline);
    let mut report = tokio::time::interval(Duration::from_secs(1));
    let mut last_bytes = 0u64;
    let reason = loop {
        tokio::select! {
            _ = &mut deadline => break "時間到".to_string(),
            _ = tokio::signal::ctrl_c() => break "Ctrl+C".to_string(),
            _ = report.tick() => {
                let stats = frames.1.stats();
                let sent = sink.sent_bytes();
                println!(
                    "  已編碼 {} 張，編碼 {:.1} ms，{:.1} Mbit/s，丟棄 {} 包",
                    stats.frames_encoded,
                    stats.last_encode_us as f64 / 1000.0,
                    (sent - last_bytes) as f64 * 8.0 / 1_000_000.0,
                    sink.dropped_packets()
                );
                last_bytes = sent;
                if sink.is_closed() { break "媒體通道中斷".to_string(); }
            }
            ev = session.next_event() => match ev {
                Some(SessionEvent::Message(ControlMessage::RequestIdr)) => frames.1.request_keyframe(),
                Some(SessionEvent::Message(ControlMessage::StopMirror { reason })) => {
                    break format!("電視停止鏡像：{reason:?}");
                }
                Some(SessionEvent::Message(_)) => {}
                Some(SessionEvent::Closed(reason)) => break format!("連線結束：{reason:?}"),
                None => break "連線結束".to_string(),
            },
        }
    };
    println!("停止：{reason}");
    stop.store(true, Ordering::Relaxed);
    let _ = frames.0.join();
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    if let Ok(pipeline) = Arc::try_unwrap(frames.1) {
        pipeline.stop();
    }
    session.send(ControlMessage::StopMirror { reason: None });
    session.handle().close(None);
    let _ = tokio::time::timeout(Duration::from_millis(500), session.next_event()).await;
    Ok(())
}
