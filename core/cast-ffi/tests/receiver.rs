use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use cast_core::control::{ControlError, ControlSession, SessionConfig, SessionEvent};
use cast_core::media::MediaPacket;
use cast_core::mirror::{MediaSink, SendOutcome};
use cast_ffi::{
    CastReceiver, CastRequest, MirrorConfig, PairingMode, PlayerState, ReceiverConfig,
    ReceiverListener, RemoteCommand, SenderInfo, TrustedSender,
};
use cast_protocol::control::{
    AudioCodec, AudioFormat, ControlMessage, PeerInfo, PlaybackAction, PlaybackState, VideoCodec,
};
use cast_protocol::media::{StreamType, FLAG_CODEC_CONFIG, FLAG_KEYFRAME};

#[derive(Debug)]
#[allow(dead_code)] // 欄位只在失敗訊息中用到
enum Ev {
    Request(u64, SenderInfo),
    Connected(SenderInfo),
    Cast(CastRequest),
    Command(RemoteCommand),
    MirrorStart(MirrorConfig),
    MirrorStop(String),
    Disconnected(String),
    Pin(u64, String),
    Finished(u64),
    Paired(TrustedSender),
}

struct Recorder(Mutex<mpsc::Sender<Ev>>);

impl ReceiverListener for Recorder {
    fn on_connection_request(&self, request_id: u64, sender: SenderInfo) {
        self.0
            .lock()
            .unwrap()
            .send(Ev::Request(request_id, sender))
            .unwrap();
    }
    fn on_connected(&self, sender: SenderInfo) {
        self.0.lock().unwrap().send(Ev::Connected(sender)).unwrap();
    }
    fn on_cast_media(&self, request: CastRequest) {
        self.0.lock().unwrap().send(Ev::Cast(request)).unwrap();
    }
    fn on_remote_command(&self, command: RemoteCommand) {
        self.0.lock().unwrap().send(Ev::Command(command)).unwrap();
    }
    fn on_mirror_start(&self, config: MirrorConfig) {
        self.0
            .lock()
            .unwrap()
            .send(Ev::MirrorStart(config))
            .unwrap();
    }
    fn on_mirror_stop(&self, reason: String) {
        self.0.lock().unwrap().send(Ev::MirrorStop(reason)).unwrap();
    }
    fn on_pin_pairing(&self, request_id: u64, _sender: SenderInfo, pin: String) {
        self.0
            .lock()
            .unwrap()
            .send(Ev::Pin(request_id, pin))
            .unwrap();
    }
    fn on_request_finished(&self, request_id: u64) {
        self.0
            .lock()
            .unwrap()
            .send(Ev::Finished(request_id))
            .unwrap();
    }
    fn on_paired(&self, sender: TrustedSender) {
        self.0.lock().unwrap().send(Ev::Paired(sender)).unwrap();
    }
    fn on_disconnected(&self, reason: String) {
        self.0
            .lock()
            .unwrap()
            .send(Ev::Disconnected(reason))
            .unwrap();
    }
}

fn config() -> ReceiverConfig {
    ReceiverConfig {
        device_id: "tv-1".into(),
        device_name: "客廳 Android TV".into(),
        codecs: vec!["h264".into(), "aac".into()],
        max_res: "3840x2160@60".into(),
        control_port: 0,
        advertise: false,
        pairing_mode: PairingMode::Confirm,
        trusted_senders: vec![],
    }
}

fn sender_peer() -> PeerInfo {
    PeerInfo {
        protocol_version: 1,
        device_id: "pc-1".into(),
        device_name: "書房電腦".into(),
        codecs: vec![],
        max_res: String::new(),
    }
}

/// 下一個事件；略過配對收尾的事件（另有測試專門檢查）。
fn next(rx: &mpsc::Receiver<Ev>) -> Ev {
    loop {
        match next_any(rx) {
            Ev::Finished(_) | Ev::Paired(_) => continue,
            ev => return ev,
        }
    }
}

fn next_any(rx: &mpsc::Receiver<Ev>) -> Ev {
    rx.recv_timeout(Duration::from_secs(5))
        .expect("listener event")
}

/// 在另一個執行期扮演發送端。
fn sender_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn full_cast_flow() {
    let (tx, rx) = mpsc::channel();
    let receiver = CastReceiver::new(config(), Arc::new(Recorder(Mutex::new(tx)))).unwrap();
    let port = receiver.control_port();
    assert!(port > 0);

    let rt = sender_runtime();
    let connect = rt.spawn(ControlSession::connect(
        ("127.0.0.1", port),
        sender_peer(),
        None,
        SessionConfig::default(),
    ));

    let Ev::Request(id, info) = next(&rx) else {
        panic!("expected request")
    };
    assert_eq!(info.device_name, "書房電腦");
    receiver.respond_connection(id, true);
    let Ev::Connected(_) = next(&rx) else {
        panic!("expected connected")
    };

    let mut session = rt.block_on(connect).unwrap().unwrap();
    assert_eq!(session.peer().device_name, "客廳 Android TV");
    assert!(session.token().is_some());

    session.send(ControlMessage::CastMedia {
        url: "http://192.168.1.10:8080/media/abc.mkv".into(),
        subtitle_url: Some("http://192.168.1.10:8080/media/def.srt".into()),
        title: "movie.mkv".into(),
        duration_ms: None,
        start_position_ms: 0,
    });
    let Ev::Cast(req) = next(&rx) else {
        panic!("expected cast")
    };
    assert_eq!(req.title, "movie.mkv");
    assert_eq!(
        req.subtitle_url.as_deref(),
        Some("http://192.168.1.10:8080/media/def.srt")
    );

    session.send(ControlMessage::PlaybackCtrl(PlaybackAction::Seek {
        position_ms: 1234,
    }));
    assert!(matches!(
        next(&rx),
        Ev::Command(RemoteCommand::Seek { position_ms: 1234 })
    ));
    session.send(ControlMessage::PlaybackCtrl(PlaybackAction::SetVolume {
        volume: 250,
    }));
    let ev = next(&rx);
    assert!(
        matches!(ev, Ev::Command(RemoteCommand::SetVolume { volume: 100 })),
        "{ev:?}"
    );

    receiver.report_status(PlayerState::Playing, 5000, Some(60_000), 40);
    let ev = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), session.next_event()).await
        })
        .unwrap();
    assert_eq!(
        ev,
        Some(SessionEvent::Message(ControlMessage::PlaybackStatus {
            state: PlaybackState::Playing,
            position_ms: 5000,
            duration_ms: Some(60_000),
            volume: 40,
        }))
    );

    receiver.disconnect();
    assert!(matches!(next(&rx), Ev::Disconnected(_)));
    receiver.shutdown();
    assert!(!receiver.is_running());
}

#[test]
fn rejected_sender_gets_error() {
    let (tx, rx) = mpsc::channel();
    let receiver = CastReceiver::new(config(), Arc::new(Recorder(Mutex::new(tx)))).unwrap();
    let rt = sender_runtime();
    let connect = rt.spawn(ControlSession::connect(
        ("127.0.0.1", receiver.control_port()),
        sender_peer(),
        None,
        SessionConfig::default(),
    ));
    let Ev::Request(id, _) = next(&rx) else {
        panic!("expected request")
    };
    receiver.respond_connection(id, false);
    let err = rt.block_on(connect).unwrap().err().unwrap();
    assert!(matches!(err, ControlError::Rejected(_)));
}

/// 建立已接受的連線。
fn connected(
    receiver: &CastReceiver,
    rx: &mpsc::Receiver<Ev>,
    rt: &tokio::runtime::Runtime,
) -> ControlSession {
    let connect = rt.spawn(ControlSession::connect(
        ("127.0.0.1", receiver.control_port()),
        sender_peer(),
        None,
        SessionConfig::default(),
    ));
    let Ev::Request(id, _) = next(rx) else {
        panic!("expected request")
    };
    receiver.respond_connection(id, true);
    let Ev::Connected(_) = next(rx) else {
        panic!("expected connected")
    };
    rt.block_on(connect).unwrap().unwrap()
}

fn next_message(rt: &tokio::runtime::Runtime, session: &mut ControlSession) -> ControlMessage {
    match rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), session.next_event()).await
        })
        .expect("control event")
    {
        Some(SessionEvent::Message(m)) => m,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn mirror_flow() {
    let (tx, rx) = mpsc::channel();
    let receiver = CastReceiver::new(config(), Arc::new(Recorder(Mutex::new(tx)))).unwrap();
    let rt = sender_runtime();
    let mut session = connected(&receiver, &rx, &rt);
    assert!(!receiver.is_mirroring());
    assert!(receiver.next_video_frame(10).is_none());

    session.send(ControlMessage::StartMirror {
        width: 1280,
        height: 720,
        fps: 60,
        codec: VideoCodec::H264,
        bitrate_bps: 8_000_000,
        audio: Some(AudioFormat {
            codec: AudioCodec::PcmS16le,
            sample_rate: 48_000,
            channels: 2,
        }),
    });
    let Ev::MirrorStart(cfg) = next(&rx) else {
        panic!("expected mirror start")
    };
    assert_eq!(cfg.video_mime, "video/avc");
    assert_eq!((cfg.width, cfg.height, cfg.fps), (1280, 720, 60));
    assert_eq!(cfg.audio_sample_rate, Some(48_000));
    assert_eq!(cfg.audio_mime.as_deref(), Some("audio/raw"));
    assert!(receiver.is_mirroring());

    let ControlMessage::MirrorReady { media_port } = next_message(&rt, &mut session) else {
        panic!("expected MIRROR_READY")
    };
    let sink = rt
        .block_on(MediaSink::connect(([127, 0, 0, 1], media_port).into()))
        .unwrap();
    let packet = |stream_type, flags, ts, n| MediaPacket {
        stream_type,
        flags,
        timestamp_us: ts,
        payload: vec![1; n],
    };
    assert_eq!(
        sink.send(packet(StreamType::Video, FLAG_CODEC_CONFIG, 0, 20)),
        SendOutcome::Queued
    );
    sink.send(packet(StreamType::Video, FLAG_KEYFRAME, 0, 5000));
    sink.send(packet(StreamType::Audio, 0, 10_000, 1920));
    sink.send(packet(StreamType::Video, 0, 16_666, 800));

    let config_frame = receiver.next_video_frame(5000).expect("config");
    assert!(config_frame.codec_config && !config_frame.keyframe);
    let key = receiver.next_video_frame(5000).expect("keyframe");
    assert!(key.keyframe);
    assert_eq!(key.data.len(), 5000);
    let delta = receiver.next_video_frame(5000).expect("delta");
    assert_eq!(delta.timestamp_us, 16_666);
    let audio = receiver.next_audio_frame(5000).expect("audio");
    assert_eq!(audio.data.len(), 1920);

    // 發送端停止 → 電視收到 on_mirror_stop，佇列結束。
    session.send(ControlMessage::StopMirror { reason: None });
    assert!(matches!(next(&rx), Ev::MirrorStop(_)));
    assert!(!receiver.is_mirroring());
    assert!(receiver.next_video_frame(10).is_none());

    // 再開一次，這次由電視端結束，發送端收到 STOP_MIRROR。
    session.send(ControlMessage::StartMirror {
        width: 640,
        height: 360,
        fps: 30,
        codec: VideoCodec::H264,
        bitrate_bps: 2_000_000,
        audio: None,
    });
    let Ev::MirrorStart(cfg) = next(&rx) else {
        panic!("expected mirror start")
    };
    assert_eq!(cfg.audio_sample_rate, None);
    assert_eq!(cfg.audio_mime, None);
    assert!(matches!(
        next_message(&rt, &mut session),
        ControlMessage::MirrorReady { .. }
    ));
    receiver.stop_mirror();
    assert!(matches!(
        next_message(&rt, &mut session),
        ControlMessage::StopMirror { .. }
    ));
    assert!(!receiver.is_mirroring());
    receiver.shutdown();
}

#[test]
fn pin_pairing_and_trusted_token() {
    let (tx, rx) = mpsc::channel();
    let mut cfg = config();
    cfg.pairing_mode = PairingMode::Pin;
    let receiver = CastReceiver::new(cfg, Arc::new(Recorder(Mutex::new(tx)))).unwrap();
    let port = receiver.control_port();
    let rt = sender_runtime();

    // 第一次：電視顯示 PIN，發送端先輸錯一次再輸對。
    let (pin_tx, mut pin_rx) = tokio::sync::mpsc::channel(1);
    let connect = rt.spawn(ControlSession::connect_with_pin(
        ("127.0.0.1", port),
        sender_peer(),
        None,
        SessionConfig::default(),
        Some(pin_tx),
    ));
    let Ev::Pin(id, pin) = next_any(&rx) else {
        panic!("expected PIN")
    };
    let answer = rt.spawn(async move {
        let first: cast_core::control::PinRequest = pin_rx.recv().await.unwrap();
        first.reply.send(Some("abcd".into())).unwrap();
        let second = pin_rx.recv().await.unwrap();
        assert!(second.retry);
        second.reply.send(Some(pin)).unwrap();
    });
    let Ev::Finished(done) = next_any(&rx) else {
        panic!("expected finished")
    };
    assert_eq!(done, id);
    let Ev::Paired(trusted) = next_any(&rx) else {
        panic!("expected paired")
    };
    assert_eq!(trusted.device_id, "pc-1");
    let Ev::Connected(_) = next_any(&rx) else {
        panic!("expected connected")
    };
    rt.block_on(answer).unwrap();
    let session = rt.block_on(connect).unwrap().unwrap();
    let token = session.token().unwrap().to_string();
    assert_eq!(token, trusted.token);
    drop(session);
    let Ev::Disconnected(_) = next_any(&rx) else {
        panic!("expected disconnected")
    };

    // 第二次帶著 Token：不用再輸入 PIN。
    let session = rt
        .block_on(ControlSession::connect(
            ("127.0.0.1", port),
            sender_peer(),
            Some(token.clone()),
            SessionConfig::default(),
        ))
        .unwrap();
    assert_eq!(session.token(), Some(token.as_str()));
    let Ev::Connected(_) = next_any(&rx) else {
        panic!("expected connected without PIN")
    };
    drop(session);
    let Ev::Disconnected(_) = next_any(&rx) else {
        panic!("expected disconnected")
    };

    // 清除信任清單後，舊 Token 不再有效；電視上取消就會被拒絕。
    receiver.set_trusted_senders(vec![]);
    let connect = rt.spawn(ControlSession::connect(
        ("127.0.0.1", port),
        sender_peer(),
        Some(token),
        SessionConfig::default(),
    ));
    let Ev::Pin(id, _) = next_any(&rx) else {
        panic!("expected PIN again")
    };
    receiver.respond_connection(id, false);
    let err = rt.block_on(connect).unwrap().err().unwrap();
    // 沒有輸入方式的發送端會先停在 PIN；電視取消後連線被關閉。
    assert!(
        matches!(err, ControlError::PinRequired | ControlError::Rejected(_)),
        "{err:?}"
    );
}

#[test]
fn receiver_reports_dropped_frames() {
    let (tx, rx) = mpsc::channel();
    let receiver = CastReceiver::new(config(), Arc::new(Recorder(Mutex::new(tx)))).unwrap();
    let rt = sender_runtime();
    let mut session = connected(&receiver, &rx, &rt);
    session.send(ControlMessage::StartMirror {
        width: 64,
        height: 64,
        fps: 30,
        codec: VideoCodec::H264,
        bitrate_bps: 1_000_000,
        audio: None,
    });
    let Ev::MirrorStart(_) = next(&rx) else {
        panic!("expected mirror start")
    };
    let ControlMessage::MirrorReady { media_port } = next_message(&rt, &mut session) else {
        panic!("expected MIRROR_READY")
    };
    let sink = rt
        .block_on(MediaSink::connect(
            format!("127.0.0.1:{media_port}").parse().unwrap(),
        ))
        .unwrap();
    // 電視端不取影格：佇列塞滿後開始丟，並要求關鍵幀與回報丟影格。
    let mut saw_idr = false;
    let mut saw_feedback = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut ts = 0;
    while !(saw_idr && saw_feedback) && std::time::Instant::now() < deadline {
        for _ in 0..10 {
            ts += 33_000;
            let _ = sink.send(MediaPacket {
                stream_type: StreamType::Video,
                flags: 0,
                timestamp_us: ts,
                payload: vec![0, 0, 0, 1, 0x41, 1, 2, 3],
            });
        }
        std::thread::sleep(Duration::from_millis(100));
        while let Ok(Some(SessionEvent::Message(m))) = rt.block_on(async {
            tokio::time::timeout(Duration::from_millis(10), session.next_event()).await
        }) {
            match m {
                ControlMessage::RequestIdr => saw_idr = true,
                ControlMessage::MirrorFeedback { dropped_frames } => {
                    assert!(dropped_frames > 0);
                    saw_feedback = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_idr && saw_feedback);
    drop(receiver);
}
