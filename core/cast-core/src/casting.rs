//! 發送端「本地影片推流」的共用流程（規格書 3.3 模式 B）。

use std::net::IpAddr;
use std::path::Path;

use cast_protocol::control::ControlMessage;

use crate::media_server::{MediaEntry, MediaServer, MediaServerError};
use crate::net::local_ip_for;

/// 一次推流所登記的檔案。
#[derive(Debug, Clone)]
pub struct PreparedCast {
    pub video: MediaEntry,
    pub subtitle: Option<MediaEntry>,
    /// 送給電視的 `CAST_MEDIA` 訊息。
    pub message: ControlMessage,
}

/// 登記影片（與選用字幕），並組出要送給電視的 `CAST_MEDIA`。
///
/// `receiver_ip` 是電視的位址，用來決定 URL 要用本機哪張網卡的 IP。
pub fn prepare_cast(
    server: &MediaServer,
    video: &Path,
    subtitle: Option<&Path>,
    receiver_ip: IpAddr,
) -> Result<PreparedCast, MediaServerError> {
    let host = local_ip_for(receiver_ip)?;
    let video = server.register(video)?;
    let subtitle = subtitle.map(|s| server.register(s)).transpose()?;
    let message = ControlMessage::CastMedia {
        url: video.url(host, server.port()),
        subtitle_url: subtitle.as_ref().map(|s| s.url(host, server.port())),
        title: video.file_name.clone(),
        duration_ms: None,
        start_position_ms: 0,
    };
    Ok(PreparedCast {
        video,
        subtitle,
        message,
    })
}
