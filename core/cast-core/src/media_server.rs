//! 內網 HTTP 影片伺服器（規格書 3.3 模式 B、4.1）。
//!
//! 只提供明確登記過的檔案，每個檔案對應一個隨機 token：
//! `http://<區網 IP>:<port>/media/<token>.<副檔名>`。
//! 支援 HTTP Range（206 Partial Content）讓電視端可以拖拉進度條。
//!
//! 檔案可以用路徑登記，也可以直接交一個已開好的檔案（[`MediaServer::register_open`]），
//! 例如 Android 從內容提供者拿到的檔案描述元：這種檔案沒有可以再開一次的路徑，
//! 每個請求都用位置讀取（pread），多個連線同時讀也不會互相干擾。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// 每次讀取的大小。
const READ_CHUNK: u64 = 256 * 1024;

#[derive(Clone)]
enum Source {
    Path(PathBuf),
    Open {
        file: Arc<std::fs::File>,
        size: u64,
        mime: &'static str,
    },
}

type FileTable = Arc<RwLock<HashMap<String, Source>>>;

#[derive(Debug, thiserror::Error)]
pub enum MediaServerError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not a file: {0}")]
    NotAFile(PathBuf),
}

/// 已登記的檔案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaEntry {
    pub token: String,
    /// URL 路徑，例如 `/media/3f2a….mkv`。
    pub path: String,
    pub file_name: String,
    pub size: u64,
}

impl MediaEntry {
    /// 組出電視可用的完整 URL；`host` 用 [`crate::net::local_ip_for`] 取得。
    pub fn url(&self, host: IpAddr, port: u16) -> String {
        let host = match host {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        format!("http://{host}:{port}{}", self.path)
    }
}

/// 執行中的影片伺服器。Drop 時停止。
pub struct MediaServer {
    addr: SocketAddr,
    files: FileTable,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MediaServer {
    /// 啟動伺服器。一般用 `0.0.0.0:0` 讓系統挑選埠號。
    pub async fn start(bind: SocketAddr) -> Result<Self, MediaServerError> {
        let listener = TcpListener::bind(bind).await?;
        let addr = listener.local_addr()?;
        let files: FileTable = Arc::default();
        let app = Router::new()
            .route("/media/{file}", get(serve_media).head(serve_media))
            .with_state(files.clone());
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
            if let Err(e) = res {
                tracing::warn!(error = %e, "media server stopped");
            }
        });
        Ok(Self {
            addr,
            files,
            shutdown: Some(tx),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// 登記一個本地檔案（影片或字幕），回傳其 URL 資訊。
    pub fn register(&self, path: impl AsRef<Path>) -> Result<MediaEntry, MediaServerError> {
        let path = std::fs::canonicalize(path.as_ref())?;
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(MediaServerError::NotAFile(path));
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = meta.len();
        Ok(self.insert(&file_name, size, Source::Path(path)))
    }

    /// 登記一個已開好的檔案；`file_name` 決定網址的副檔名與 Content-Type。
    pub fn register_open(
        &self,
        file: std::fs::File,
        file_name: &str,
    ) -> Result<MediaEntry, MediaServerError> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(MediaServerError::NotAFile(PathBuf::from(file_name)));
        }
        let size = meta.len();
        let mime = mime_for(file_name);
        let source = Source::Open {
            file: Arc::new(file),
            size,
            mime,
        };
        Ok(self.insert(file_name, size, source))
    }

    fn insert(&self, file_name: &str, size: u64, source: Source) -> MediaEntry {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let ext = extension(file_name)
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        self.files
            .write()
            .expect("file table poisoned")
            .insert(token.clone(), source);
        MediaEntry {
            path: format!("/media/{token}{ext}"),
            token,
            file_name: file_name.to_string(),
            size,
        }
    }

    /// 取消登記，之後該 URL 會回 404。
    pub fn unregister(&self, token: &str) -> bool {
        self.files
            .write()
            .expect("file table poisoned")
            .remove(token)
            .is_some()
    }

    /// 取消所有登記。
    pub fn clear(&self) {
        self.files.write().expect("file table poisoned").clear();
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn serve_media(
    State(files): State<FileTable>,
    UrlPath(file): UrlPath<String>,
    req: Request,
) -> Response {
    let token = file.split('.').next().unwrap_or_default();
    let source = files
        .read()
        .expect("file table poisoned")
        .get(token)
        .cloned();
    match source {
        None => StatusCode::NOT_FOUND.into_response(),
        // ServeFile 負責 Range / If-Range / HEAD / Content-Type。
        Some(Source::Path(path)) => match ServeFile::new(path).oneshot(req).await {
            Ok(res) => res.map(Body::new),
            Err(e) => match e {},
        },
        Some(Source::Open { file, size, mime }) => serve_open(file, size, mime, &req),
    }
}

/// 小寫、只含英數字的副檔名。
fn extension(file_name: &str) -> Option<String> {
    Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|e| e.to_ascii_lowercase())
}

fn mime_for(file_name: &str) -> &'static str {
    match extension(file_name).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("avi") => "video/x-msvideo",
        Some("ts" | "m2ts" | "mts") => "video/mp2t",
        Some("3gp") => "video/3gpp",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("srt") => "application/x-subrip",
        Some("ass" | "ssa") => "text/x-ssa",
        Some("vtt") => "text/vtt",
        _ => "application/octet-stream",
    }
}

/// 解析單一區段的 `Range: bytes=...`；回傳 `[start, end)`。`Err(())` 表示範圍不合法。
fn parse_range(value: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Ok(None); // 不認得的單位就當沒有 Range
    };
    // 多段範圍只取第一段。
    let first = spec.split(',').next().unwrap_or_default().trim();
    let (a, b) = first.split_once('-').ok_or(())?;
    let (a, b) = (a.trim(), b.trim());
    let range = if a.is_empty() {
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        (size.saturating_sub(n), size)
    } else {
        let start: u64 = a.parse().map_err(|_| ())?;
        let end = if b.is_empty() {
            size
        } else {
            b.parse::<u64>()
                .map_err(|_| ())?
                .saturating_add(1)
                .min(size)
        };
        (start, end)
    };
    if range.0 >= size || range.0 >= range.1 {
        return Err(());
    }
    Ok(Some(range))
}

fn serve_open(file: Arc<std::fs::File>, size: u64, mime: &'static str, req: &Request) -> Response {
    let range = match req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|v| parse_range(v, size))
        .transpose()
    {
        Ok(r) => r.flatten(),
        Err(()) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .unwrap_or_default();
        }
    };
    let (start, end) = range.unwrap_or((0, size));
    let mut res = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
        .header(header::CONTENT_LENGTH, end - start);
    res = if range.is_some() {
        res.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{size}", end - 1),
        )
    } else {
        res.status(StatusCode::OK)
    };
    let body = if req.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(futures_util::stream::try_unfold(start, move |pos| {
            let file = file.clone();
            async move {
                if pos >= end {
                    return Ok(None);
                }
                let n = READ_CHUNK.min(end - pos);
                let buf = tokio::task::spawn_blocking(move || read_at(&file, pos, n))
                    .await
                    .map_err(io::Error::other)??;
                if buf.is_empty() {
                    // 檔案在播放中被截短了。
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                let next = pos + buf.len() as u64;
                Ok::<_, io::Error>(Some((Bytes::from(buf), next)))
            }
        }))
    };
    res.body(body).unwrap_or_default()
}

/// 從 `offset` 讀最多 `len` 位元組，不動到檔案目前的位置。
fn read_at(file: &std::fs::File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    let mut filled = 0;
    while filled < buf.len() {
        #[cfg(unix)]
        let n =
            std::os::unix::fs::FileExt::read_at(file, &mut buf[filled..], offset + filled as u64);
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(
            file,
            &mut buf[filled..],
            offset + filled as u64,
        );
        match n {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Ok(Some((0, 100))));
        assert_eq!(parse_range("bytes=900-", 1000), Ok(Some((900, 1000))));
        assert_eq!(parse_range("bytes=-100", 1000), Ok(Some((900, 1000))));
        assert_eq!(parse_range("bytes=990-5000", 1000), Ok(Some((990, 1000))));
        assert_eq!(parse_range("bytes=0-1,5-9", 1000), Ok(Some((0, 2))));
        assert_eq!(parse_range("items=0-1", 1000), Ok(None));
        assert_eq!(parse_range("bytes=1000-", 1000), Err(()));
        assert_eq!(parse_range("bytes=5-2", 1000), Err(()));
        assert_eq!(parse_range("bytes=abc", 1000), Err(()));
    }

    #[test]
    fn mime_from_name() {
        assert_eq!(mime_for("假期.MKV"), "video/x-matroska");
        assert_eq!(mime_for("a.srt"), "application/x-subrip");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }
}
