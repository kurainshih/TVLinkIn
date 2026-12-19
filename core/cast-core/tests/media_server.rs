use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};

use cast_core::media_server::MediaServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 送出原始 HTTP/1.1 請求並回傳（狀態行 + 標頭, 本文）。
async fn http(port: u16, method: &str, path: &str, extra: &str) -> (String, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    (
        String::from_utf8_lossy(&buf[..split]).to_lowercase(),
        buf[split + 4..].to_vec(),
    )
}

fn sample_file(ext: &str) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new().suffix(ext).tempfile().unwrap();
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    f.write_all(&data).unwrap();
    f
}

#[tokio::test]
async fn serves_full_and_range_requests() {
    let server = MediaServer::start("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let file = sample_file(".MP4");
    let entry = server.register(file.path()).unwrap();
    assert!(entry.path.ends_with(".mp4"));
    assert_eq!(entry.size, 1000);
    assert_eq!(
        entry.url(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)), 8080),
        format!("http://192.168.1.2:8080{}", entry.path)
    );

    let (head, body) = http(server.port(), "GET", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: video/mp4"), "{head}");
    assert!(head.contains("accept-ranges: bytes"), "{head}");
    assert_eq!(body.len(), 1000);

    let (head, body) = http(
        server.port(),
        "GET",
        &entry.path,
        "Range: bytes=100-199\r\n",
    )
    .await;
    assert!(head.starts_with("http/1.1 206"), "{head}");
    assert!(head.contains("content-range: bytes 100-199/1000"), "{head}");
    assert_eq!(
        body,
        (100..200u32).map(|i| (i % 251) as u8).collect::<Vec<_>>()
    );

    let (head, body) = http(server.port(), "GET", &entry.path, "Range: bytes=990-\r\n").await;
    assert!(head.starts_with("http/1.1 206"), "{head}");
    assert_eq!(body.len(), 10);

    let (head, _) = http(server.port(), "GET", &entry.path, "Range: bytes=5000-\r\n").await;
    assert!(head.starts_with("http/1.1 416"), "{head}");

    let (head, body) = http(server.port(), "HEAD", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-length: 1000"), "{head}");
    assert!(body.is_empty());
}

#[tokio::test]
async fn only_registered_files_are_served() {
    let server = MediaServer::start("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let (head, _) = http(server.port(), "GET", "/media/nope.mp4", "").await;
    assert!(head.starts_with("http/1.1 404"), "{head}");
    let (head, _) = http(server.port(), "GET", "/etc/passwd", "").await;
    assert!(head.starts_with("http/1.1 404"), "{head}");

    let file = sample_file(".srt");
    let entry = server.register(file.path()).unwrap();
    let (head, _) = http(server.port(), "GET", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 200"), "{head}");

    assert!(server.unregister(&entry.token));
    let (head, _) = http(server.port(), "GET", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 404"), "{head}");
}

#[tokio::test]
async fn rejects_directories() {
    let server = MediaServer::start("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    assert!(server.register(dir.path()).is_err());
    assert!(server.register(dir.path().join("missing.mp4")).is_err());
}

#[tokio::test]
async fn serves_an_already_open_file() {
    let server = MediaServer::start("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let file = sample_file(".tmp");
    let open = std::fs::File::open(file.path()).unwrap();
    // 檔名決定副檔名；路徑本身不必存在。
    let entry = server.register_open(open, "假期影片.MKV").unwrap();
    assert!(entry.path.ends_with(".mkv"), "{}", entry.path);
    assert_eq!(entry.file_name, "假期影片.MKV");
    assert_eq!(entry.size, 1000);
    let expected: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();

    let (head, body) = http(server.port(), "GET", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: video/x-matroska"), "{head}");
    assert!(head.contains("accept-ranges: bytes"), "{head}");
    assert_eq!(body, expected);

    // 兩個區段同時讀，結果不互相干擾。
    let (a, b) = tokio::join!(
        http(
            server.port(),
            "GET",
            &entry.path,
            "Range: bytes=100-199\r\n"
        ),
        http(server.port(), "GET", &entry.path, "Range: bytes=-50\r\n"),
    );
    assert!(a.0.starts_with("http/1.1 206"), "{}", a.0);
    assert!(a.0.contains("content-range: bytes 100-199/1000"), "{}", a.0);
    assert_eq!(a.1, expected[100..200]);
    assert!(b.0.contains("content-range: bytes 950-999/1000"), "{}", b.0);
    assert_eq!(b.1, expected[950..]);

    let (head, body) = http(server.port(), "HEAD", &entry.path, "").await;
    assert!(head.contains("content-length: 1000"), "{head}");
    assert!(body.is_empty());

    let (head, _) = http(server.port(), "GET", &entry.path, "Range: bytes=5000-\r\n").await;
    assert!(head.starts_with("http/1.1 416"), "{head}");
    assert!(head.contains("content-range: bytes */1000"), "{head}");

    assert!(server.unregister(&entry.token));
    let (head, _) = http(server.port(), "GET", &entry.path, "").await;
    assert!(head.starts_with("http/1.1 404"), "{head}");
}
