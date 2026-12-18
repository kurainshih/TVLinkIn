//! 內網 HTTP 影片伺服器（規格書 3.3 模式 B、4.1）。
//!
//! 只提供明確登記過的檔案，每個檔案對應一個隨機 token：
//! `http://<區網 IP>:<port>/media/<token>.<副檔名>`。
//! 支援 HTTP Range（206 Partial Content）讓電視端可以拖拉進度條。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tower::ServiceExt;
use tower_http::services::ServeFile;

type FileTable = Arc<RwLock<HashMap<String, PathBuf>>>;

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
        let token = uuid::Uuid::new_v4().simple().to_string();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.files
            .write()
            .expect("file table poisoned")
            .insert(token.clone(), path);
        Ok(MediaEntry {
            path: format!("/media/{token}{ext}"),
            token,
            file_name,
            size: meta.len(),
        })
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
    let path = files
        .read()
        .expect("file table poisoned")
        .get(token)
        .cloned();
    let Some(path) = path else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // ServeFile 負責 Range / If-Range / HEAD / Content-Type。
    match ServeFile::new(path).oneshot(req).await {
        Ok(res) => res.map(Body::new),
        Err(e) => match e {},
    }
}
