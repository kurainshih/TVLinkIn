use std::time::Duration;

use cast_core::control::{
    read_message, write_message, CloseReason, ControlError, ControlListener, ControlSession,
    SessionConfig, SessionEvent,
};
use cast_protocol::control::{ControlMessage, PeerInfo, PlaybackAction};
use tokio::net::TcpStream;

fn peer(name: &str) -> PeerInfo {
    PeerInfo {
        protocol_version: 1,
        device_id: format!("{name}-id"),
        device_name: name.into(),
        codecs: vec!["h264".into()],
        max_res: "1920x1080@60".into(),
    }
}

fn fast() -> SessionConfig {
    SessionConfig {
        heartbeat_interval: Duration::from_millis(50),
        heartbeat_timeout: Duration::from_millis(300),
        handshake_timeout: Duration::from_secs(2),
    }
}

#[tokio::test]
async fn handshake_and_messages_both_ways() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let incoming = listener.accept().await.unwrap();
        assert_eq!(incoming.peer().device_name, "Sender");
        assert_eq!(incoming.token(), None);
        incoming
            .accept(peer("TV"), Some("tok-1".into()))
            .await
            .unwrap()
    });

    let mut sender = ControlSession::connect(addr, peer("Sender"), None, fast())
        .await
        .unwrap();
    let mut tv = server.await.unwrap();
    assert_eq!(sender.peer().device_name, "TV");
    assert_eq!(sender.token(), Some("tok-1"));

    let cast = ControlMessage::CastMedia {
        url: "http://127.0.0.1:1/media/x.mp4".into(),
        subtitle_url: None,
        title: "x.mp4".into(),
        duration_ms: None,
        start_position_ms: 0,
    };
    assert!(sender.send(cast.clone()));
    assert_eq!(tv.next_event().await, Some(SessionEvent::Message(cast)));

    let ctrl = ControlMessage::PlaybackCtrl(PlaybackAction::Seek { position_ms: 5000 });
    sender.send(ctrl.clone());
    assert_eq!(tv.next_event().await, Some(SessionEvent::Message(ctrl)));

    // 等過幾次心跳，確認心跳不會變成事件、連線也不會被判斷逾時。
    tokio::time::sleep(Duration::from_millis(500)).await;
    let status = ControlMessage::PlaybackStatus {
        state: cast_protocol::control::PlaybackState::Playing,
        position_ms: 5000,
        duration_ms: Some(10_000),
        volume: 50,
    };
    tv.send(status.clone());
    assert_eq!(
        sender.next_event().await,
        Some(SessionEvent::Message(status))
    );

    sender.handle().close(Some("done".into()));
    assert_eq!(
        tv.next_event().await,
        Some(SessionEvent::Closed(CloseReason::PeerBye(Some(
            "done".into()
        ))))
    );
    assert_eq!(
        sender.next_event().await,
        Some(SessionEvent::Closed(CloseReason::Local))
    );
    assert_eq!(sender.next_event().await, None);
}

#[tokio::test]
async fn receiver_can_reject() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let incoming = listener.accept().await.unwrap();
        incoming.reject(peer("TV"), "user denied").await.unwrap();
    });
    let err = ControlSession::connect(addr, peer("Sender"), None, fast())
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ControlError::Rejected(r) if r == "user denied"));
}

#[tokio::test]
async fn silent_peer_times_out() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        listener
            .accept()
            .await
            .unwrap()
            .accept(peer("TV"), None)
            .await
            .unwrap()
    });

    // 手寫的發送端：完成交握後就不再送心跳。
    let mut raw = TcpStream::connect(addr).await.unwrap();
    write_message(
        &mut raw,
        &ControlMessage::Hello {
            peer: peer("Mute"),
            token: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_message(&mut raw).await.unwrap(),
        ControlMessage::HelloAck { accepted: true, .. }
    ));

    let mut tv = server.await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(3), tv.next_event())
        .await
        .unwrap();
    assert_eq!(
        ev,
        Some(SessionEvent::Closed(CloseReason::HeartbeatTimeout))
    );
    drop(raw);
}

#[tokio::test]
async fn dropped_connection_is_reported() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        listener
            .accept()
            .await
            .unwrap()
            .accept(peer("TV"), None)
            .await
            .unwrap()
    });
    let mut raw = TcpStream::connect(addr).await.unwrap();
    write_message(
        &mut raw,
        &ControlMessage::Hello {
            peer: peer("Gone"),
            token: None,
        },
    )
    .await
    .unwrap();
    read_message(&mut raw).await.unwrap();
    let mut tv = server.await.unwrap();
    drop(raw);
    let ev = tokio::time::timeout(Duration::from_secs(3), tv.next_event())
        .await
        .unwrap();
    assert!(matches!(ev, Some(SessionEvent::Closed(CloseReason::Io(_)))));
}

#[tokio::test]
async fn handshake_ignores_garbage_connections() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { listener.accept().await.map(|i| i.peer().clone()) });

    // 一個送垃圾資料的連線不該讓 accept 失敗。
    let mut bad = TcpStream::connect(addr).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut bad, &[0xff, 0xff, 0xff, 0xff])
        .await
        .unwrap();
    drop(bad);

    let _good = tokio::spawn(ControlSession::connect(addr, peer("Good"), None, fast()));
    let got = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got.device_name, "Good");
}

#[tokio::test]
async fn heartbeat_measures_round_trip_time() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        listener
            .accept()
            .await
            .unwrap()
            .accept(peer("TV"), None)
            .await
            .unwrap()
    });
    let sender = ControlSession::connect(addr, peer("Sender"), None, fast())
        .await
        .unwrap();
    let tv = server.await.unwrap();
    assert_eq!(sender.handle().rtt_ms(), None);

    tokio::time::sleep(Duration::from_millis(200)).await;
    let rtt = sender.handle().rtt_ms().expect("sender measured rtt");
    assert!(rtt < 100, "loopback rtt {rtt}ms");
    assert!(tv.handle().rtt_ms().is_some(), "both sides measure");
}

#[tokio::test]
async fn pin_pairing_retries_then_succeeds() {
    use cast_core::control::{PinOutcome, PinRequest};
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut incoming = listener.accept().await.unwrap();
        let outcome = incoming
            .verify_pin("0427", 3, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(outcome, PinOutcome::Matched);
        incoming
            .accept(peer("TV"), Some("tok-pin".into()))
            .await
            .unwrap()
    });

    let (tx, mut rx) = tokio::sync::mpsc::channel::<PinRequest>(1);
    let prompt = tokio::spawn(async move {
        let first = rx.recv().await.unwrap();
        assert_eq!((first.attempts_left, first.retry), (3, false));
        first.reply.send(Some("1111".into())).unwrap();
        let second = rx.recv().await.unwrap();
        assert_eq!((second.attempts_left, second.retry), (2, true));
        second.reply.send(Some(" 0427 ".into())).unwrap();
    });

    let sender = ControlSession::connect_with_pin(addr, peer("Sender"), None, fast(), Some(tx))
        .await
        .unwrap();
    prompt.await.unwrap();
    let _tv = server.await.unwrap();
    assert_eq!(sender.token(), Some("tok-pin"));
}

#[tokio::test]
async fn pin_pairing_fails_after_attempts() {
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut incoming = listener.accept().await.unwrap();
        let outcome = incoming
            .verify_pin("0427", 2, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(outcome, cast_core::control::PinOutcome::Failed);
        incoming.reject(peer("TV"), "wrong PIN").await.unwrap();
    });

    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(req) = rx.recv().await {
            let req: cast_core::control::PinRequest = req;
            let _ = req.reply.send(Some("9999".into()));
        }
    });
    let err = ControlSession::connect_with_pin(addr, peer("Sender"), None, fast(), Some(tx))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ControlError::Rejected(r) if r == "wrong PIN"));
    server.await.unwrap();

    // 沒提供輸入方式時直接回報需要 PIN。
    let listener = ControlListener::bind("127.0.0.1:0", fast()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut incoming = listener.accept().await.unwrap();
        let _ = incoming.verify_pin("1234", 3, Duration::from_secs(2)).await;
    });
    let err = ControlSession::connect(addr, peer("Sender"), None, fast())
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ControlError::PinRequired));
}

#[test]
fn random_pin_is_four_digits() {
    for _ in 0..100 {
        let pin = cast_core::control::random_pin();
        assert_eq!(pin.len(), 4);
        assert!(pin.chars().all(|c| c.is_ascii_digit()));
    }
    assert!(cast_core::control::constant_time_eq("0427", "0427"));
    assert!(!cast_core::control::constant_time_eq("0427", "0428"));
    assert!(!cast_core::control::constant_time_eq("0427", "042"));
}
