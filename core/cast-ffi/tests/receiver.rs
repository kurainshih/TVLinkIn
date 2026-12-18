use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use cast_core::control::{ControlError, ControlSession, SessionConfig, SessionEvent};
use cast_ffi::{
    CastReceiver, CastRequest, PlayerState, ReceiverConfig, ReceiverListener, RemoteCommand,
    SenderInfo,
};
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction, PlaybackState};

#[derive(Debug)]
#[allow(dead_code)] // 欄位只在失敗訊息中用到
enum Ev {
    Request(u64, SenderInfo),
    Connected(SenderInfo),
    Cast(CastRequest),
    Command(RemoteCommand),
    Disconnected(String),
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

fn next(rx: &mpsc::Receiver<Ev>) -> Ev {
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
