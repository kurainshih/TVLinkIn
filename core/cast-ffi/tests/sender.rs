use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use cast_core::control::{read_message, write_message};
use cast_ffi::{
    CastReceiver, CastRequest, CastSender, MirrorConfig, MirrorRequest, PairingMode, PlaybackInfo,
    PlayerState, ReceiverConfig, ReceiverListener, RemoteCommand, SenderInfo, SenderListener,
    TrustedSender, TvDevice,
};
use cast_protocol::control::{ControlMessage, PeerInfo};

#[derive(Debug)]
#[allow(dead_code)]
enum Tv {
    Pin(String),
    Paired(TrustedSender),
    Connected,
    MirrorStart(MirrorConfig),
    MirrorStop(String),
    Cast(CastRequest),
    Remote(RemoteCommand),
    Other,
}

struct TvRec(Mutex<mpsc::Sender<Tv>>);

impl TvRec {
    fn send(&self, ev: Tv) {
        let _ = self.0.lock().unwrap().send(ev);
    }
}

impl ReceiverListener for TvRec {
    fn on_connection_request(&self, _: u64, _: SenderInfo) {
        self.send(Tv::Other)
    }
    fn on_pin_pairing(&self, _: u64, _: SenderInfo, pin: String) {
        self.send(Tv::Pin(pin))
    }
    fn on_request_finished(&self, _: u64) {}
    fn on_paired(&self, sender: TrustedSender) {
        self.send(Tv::Paired(sender))
    }
    fn on_connected(&self, _: SenderInfo) {
        self.send(Tv::Connected)
    }
    fn on_cast_media(&self, request: CastRequest) {
        self.send(Tv::Cast(request))
    }
    fn on_remote_command(&self, command: RemoteCommand) {
        self.send(Tv::Remote(command))
    }
    fn on_mirror_start(&self, config: MirrorConfig) {
        self.send(Tv::MirrorStart(config))
    }
    fn on_mirror_stop(&self, reason: String) {
        self.send(Tv::MirrorStop(reason))
    }
    fn on_disconnected(&self, _: String) {}
}

#[derive(Debug, PartialEq)]
enum Phone {
    Keyframe,
    Bitrate(u32),
    Reconnecting,
    Reconnected,
    MirrorStop,
    Disconnected,
    Playback(PlaybackInfo),
}

struct PhoneRec {
    events: Mutex<mpsc::Sender<Phone>>,
    pin: Mutex<mpsc::Receiver<String>>,
}

impl SenderListener for PhoneRec {
    fn on_device_found(&self, _: TvDevice) {}
    fn on_device_lost(&self, _: String) {}
    fn on_pin_required(&self, _: u8, _: bool) -> Option<String> {
        self.pin
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .ok()
    }
    fn on_keyframe_request(&self) {
        let _ = self.events.lock().unwrap().send(Phone::Keyframe);
    }
    fn on_bitrate_change(&self, bps: u32) {
        let _ = self.events.lock().unwrap().send(Phone::Bitrate(bps));
    }
    fn on_reconnecting(&self) {
        let _ = self.events.lock().unwrap().send(Phone::Reconnecting);
    }
    fn on_reconnected(&self) {
        let _ = self.events.lock().unwrap().send(Phone::Reconnected);
    }
    fn on_mirror_stop(&self, _: String) {
        let _ = self.events.lock().unwrap().send(Phone::MirrorStop);
    }
    fn on_disconnected(&self, _: String) {
        let _ = self.events.lock().unwrap().send(Phone::Disconnected);
    }
    fn on_playback_status(&self, info: PlaybackInfo) {
        let _ = self.events.lock().unwrap().send(Phone::Playback(info));
    }
}

fn phone() -> (Arc<CastSender>, mpsc::Receiver<Phone>, mpsc::Sender<String>) {
    let (ev_tx, ev_rx) = mpsc::channel();
    let (pin_tx, pin_rx) = mpsc::channel();
    let sender = CastSender::new(
        "phone-1".into(),
        "我的手機".into(),
        Arc::new(PhoneRec {
            events: Mutex::new(ev_tx),
            pin: Mutex::new(pin_rx),
        }),
    )
    .unwrap();
    (sender, ev_rx, pin_tx)
}

fn wait<T: std::fmt::Debug>(rx: &mpsc::Receiver<T>, want: impl Fn(&T) -> bool) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let ev = rx.recv_timeout(left).expect("event");
        if want(&ev) {
            return ev;
        }
    }
}

fn mirror_request() -> MirrorRequest {
    MirrorRequest {
        width: 1280,
        height: 720,
        fps: 30,
        video_mime: "video/avc".into(),
        bitrate_bps: 6_000_000,
        audio_sample_rate: Some(48_000),
        audio_channels: Some(2),
        audio_mime: Some("audio/opus".into()),
    }
}

#[test]
fn phone_pairs_with_pin_and_mirrors() {
    let (tv_tx, tv_rx) = mpsc::channel();
    let receiver = CastReceiver::new(
        ReceiverConfig {
            device_id: "tv-1".into(),
            device_name: "客廳電視".into(),
            codecs: vec!["h264".into()],
            max_res: "1920x1080@60".into(),
            control_port: 0,
            advertise: false,
            pairing_mode: PairingMode::Pin,
            trusted_senders: vec![],
        },
        Arc::new(TvRec(Mutex::new(tv_tx))),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", receiver.control_port());

    let (sender, phone_rx, pin_tx) = phone();
    let connecting = {
        let sender = sender.clone();
        let addr = addr.clone();
        std::thread::spawn(move || sender.connect(addr, None))
    };
    let Tv::Pin(pin) = wait(&tv_rx, |e| matches!(e, Tv::Pin(_))) else {
        unreachable!()
    };
    pin_tx.send(pin).unwrap();
    let tv = connecting.join().unwrap().unwrap();
    assert_eq!(tv.device_name, "客廳電視");
    assert_eq!(tv.codecs, ["h264"]);
    let token = tv.token.clone().unwrap();
    let Tv::Paired(paired) = wait(&tv_rx, |e| matches!(e, Tv::Paired(_))) else {
        unreachable!()
    };
    assert_eq!(paired.token, token);
    assert_eq!(paired.device_name, "我的手機");

    sender.start_mirror(mirror_request()).unwrap();
    let Tv::MirrorStart(cfg) = wait(&tv_rx, |e| matches!(e, Tv::MirrorStart(_))) else {
        unreachable!()
    };
    assert_eq!((cfg.width, cfg.height), (1280, 720));
    assert_eq!(cfg.audio_sample_rate, Some(48_000));
    assert_eq!(cfg.audio_mime.as_deref(), Some("audio/opus"));

    assert!(sender.send_video(vec![0, 0, 0, 1, 0x67, 1], 0, false, true));
    assert!(sender.send_video(vec![0, 0, 0, 1, 0x65, 2], 1_000, true, false));
    assert!(sender.send_audio(vec![0; 1920], 1_000));
    let v1 = receiver.next_video_frame(2_000).unwrap();
    assert!(v1.codec_config);
    let v2 = receiver.next_video_frame(2_000).unwrap();
    assert!(v2.keyframe);
    assert_eq!(v2.timestamp_us, 1_000);
    let a = receiver.next_audio_frame(2_000).unwrap();
    assert_eq!(a.data.len(), 1920);

    // 電視要求關鍵幀，手機會收到。
    receiver.request_keyframe();
    wait(&phone_rx, |e| *e == Phone::Keyframe);

    // 電視按返回：手機收到鏡像結束，但連線還在。
    receiver.stop_mirror();
    wait(&phone_rx, |e| *e == Phone::MirrorStop);
    assert!(sender.is_connected());
    assert!(!sender.send_video(vec![1], 2_000, false, false));

    sender.disconnect();
    assert!(!sender.is_connected());

    // 帶 Token 再連：不必再輸入 PIN。
    let tv2 = sender.connect(addr, Some(token.clone())).unwrap();
    assert_eq!(tv2.token.as_deref(), Some(token.as_str()));
}

/// 連線斷掉後自動重連，並把鏡像重新開起來。
#[test]
fn phone_reconnects_and_resumes_mirror() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let tv = PeerInfo {
        protocol_version: 1,
        device_id: "tv-x".into(),
        device_name: "TV".into(),
        codecs: vec![],
        max_res: String::new(),
    };
    let (sender, phone_rx, _pin) = phone();

    // 假電視，直接讀寫控制訊息。
    async fn serve_once(
        listener: &tokio::net::TcpListener,
        media: &tokio::net::TcpListener,
        tv: &PeerInfo,
        expect_token: Option<&str>,
    ) -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let (mut s, _) = listener.accept().await.unwrap();
        let ControlMessage::Hello { token, .. } = read_message(&mut s).await.unwrap() else {
            panic!("expected HELLO")
        };
        assert_eq!(token.as_deref(), expect_token);
        let ack = ControlMessage::HelloAck {
            peer: tv.clone(),
            accepted: true,
            token: Some("tok".into()),
            reason: None,
        };
        write_message(&mut s, &ack).await.unwrap();
        loop {
            match read_message(&mut s).await.unwrap() {
                ControlMessage::StartMirror { width, .. } => {
                    assert_eq!(width, 1280);
                    break;
                }
                _ => continue,
            }
        }
        let media_port = media.local_addr().unwrap().port();
        write_message(&mut s, &ControlMessage::MirrorReady { media_port })
            .await
            .unwrap();
        let (conn, _) = media.accept().await.unwrap();
        (s, conn)
    }

    let fake = rt.spawn({
        let tv = tv.clone();
        async move {
            let media = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            // 第一次：鏡像開始後直接把 TCP 關掉，不送 BYE（模擬 Wi-Fi 斷線）。
            let first = serve_once(&listener, &media, &tv, None).await;
            drop(first);
            // 第二次：要帶 Token，並且自動重新送 START_MIRROR。
            serve_once(&listener, &media, &tv, Some("tok")).await
        }
    });

    sender.connect(format!("127.0.0.1:{port}"), None).unwrap();
    sender.start_mirror(mirror_request()).unwrap();
    // 第一條連線的 TCP 被丟掉時，對方 OS 不一定馬上通知；等心跳逾時也可以。
    wait(&phone_rx, |e| *e == Phone::Reconnecting);
    wait(&phone_rx, |e| *e == Phone::Reconnected);
    let _keep = rt.block_on(fake).unwrap();
    assert!(sender.is_connected());
    sender.disconnect();
}

/// 用原始 HTTP/1.1 抓網址，回傳（小寫的標頭, 本文）。
fn http_get(url: &str, extra: &str) -> (String, Vec<u8>) {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_at(rest.find('/').unwrap());
    let port = host.rsplit(':').next().unwrap();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{extra}\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    (
        String::from_utf8_lossy(&buf[..split]).to_lowercase(),
        buf[split + 4..].to_vec(),
    )
}

/// 手機推送本機影片：電視收到網址、抓得到檔案，遙控指令與播放進度雙向傳遞。
#[cfg(unix)]
#[test]
fn phone_casts_a_local_video() {
    use std::io::Write;
    use std::os::fd::IntoRawFd;

    let (tv_tx, tv_rx) = mpsc::channel();
    let receiver = CastReceiver::new(
        ReceiverConfig {
            device_id: "tv-2".into(),
            device_name: "臥室電視".into(),
            codecs: vec!["h264".into()],
            max_res: "1920x1080@60".into(),
            control_port: 0,
            advertise: false,
            pairing_mode: PairingMode::Pin,
            trusted_senders: vec![],
        },
        Arc::new(TvRec(Mutex::new(tv_tx))),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", receiver.control_port());
    let (sender, phone_rx, pin_tx) = phone();
    let connecting = {
        let sender = sender.clone();
        std::thread::spawn(move || sender.connect(addr, None))
    };
    let Tv::Pin(pin) = wait(&tv_rx, |e| matches!(e, Tv::Pin(_))) else {
        unreachable!()
    };
    pin_tx.send(pin).unwrap();
    connecting.join().unwrap().unwrap();

    let data: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
    let mut video = tempfile::tempfile().unwrap();
    video.write_all(&data).unwrap();
    let mut sub = tempfile::tempfile().unwrap();
    sub.write_all(b"1\n00:00:01,000 --> 00:00:02,000\nhi\n")
        .unwrap();
    sender
        .cast_file(
            video.into_raw_fd(),
            "海邊.mp4".into(),
            Some(sub.into_raw_fd()),
            Some("海邊.srt".into()),
            1_500,
        )
        .unwrap();
    let Tv::Cast(req) = wait(&tv_rx, |e| matches!(e, Tv::Cast(_))) else {
        unreachable!()
    };
    assert_eq!(req.title, "海邊.mp4");
    assert_eq!(req.start_position_ms, 1_500);
    assert!(req.url.ends_with(".mp4"), "{}", req.url);
    let (head, body) = http_get(&req.url, "Range: bytes=1000-1999\r\n");
    assert!(head.starts_with("http/1.1 206"), "{head}");
    assert_eq!(body, data[1000..2000]);
    let sub_url = req.subtitle_url.unwrap();
    assert!(sub_url.ends_with(".srt"));
    let (head, body) = http_get(&sub_url, "");
    assert!(head.contains("application/x-subrip"), "{head}");
    assert!(body.starts_with(b"1\n"));

    assert!(sender.send_command(RemoteCommand::Seek { position_ms: 9_000 }));
    let Tv::Remote(cmd) = wait(&tv_rx, |e| matches!(e, Tv::Remote(_))) else {
        unreachable!()
    };
    assert_eq!(cmd, RemoteCommand::Seek { position_ms: 9_000 });

    receiver.report_status(PlayerState::Playing, 9_000, Some(60_000), 70);
    let Phone::Playback(info) = wait(&phone_rx, |e| matches!(e, Phone::Playback(_))) else {
        unreachable!()
    };
    assert_eq!(info.state, PlayerState::Playing);
    assert_eq!(
        (info.position_ms, info.duration_ms, info.volume),
        (9_000, Some(60_000), 70)
    );

    // 停止後網址就失效。
    sender.stop_cast();
    let Tv::Remote(cmd) = wait(&tv_rx, |e| matches!(e, Tv::Remote(_))) else {
        unreachable!()
    };
    assert_eq!(cmd, RemoteCommand::Stop);
    let (head, _) = http_get(&req.url, "");
    assert!(head.starts_with("http/1.1 404"), "{head}");
}
