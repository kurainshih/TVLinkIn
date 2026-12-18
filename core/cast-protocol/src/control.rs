//! 控制通道訊息（規格書 5.1）。
//!
//! 線路格式：每則訊息為 `u32`（big-endian）長度前綴 + UTF-8 JSON 本文。
//! JSON 以 `"type"` 欄位區分訊息種類，例如：
//!
//! ```json
//! {"type":"PLAYBACK_CTRL","action":"SEEK","position_ms":90000}
//! ```

use serde::{Deserialize, Serialize};

/// 單則控制訊息的最大長度，防止惡意或錯誤的長度欄位耗盡記憶體。
pub const MAX_CONTROL_FRAME: usize = 1024 * 1024;

/// 心跳間隔（規格書：每 3 秒一次）。
pub const HEARTBEAT_INTERVAL_MS: u64 = 3_000;
/// 心跳逾時（規格書：10 秒判定斷線）。
pub const HEARTBEAT_TIMEOUT_MS: u64 = 10_000;

/// 雙方在 HELLO / HELLO_ACK 交換的設備資訊。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub protocol_version: u32,
    pub device_id: String,
    pub device_name: String,
    #[serde(default)]
    pub codecs: Vec<String>,
    #[serde(default)]
    pub max_res: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// 鏡像音訊的編碼格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// 16-bit little-endian 交錯 PCM。區網頻寬足夠（48 kHz 立體聲約 1.5 Mbps），
    /// 不必編碼、延遲最低，是預設。
    PcmS16le,
    /// Opus（規格書 3.3）。每個音訊封包是一個完整的 Opus 封包（不含 Ogg 外框），
    /// 取樣率只能是 8/12/16/24/48 kHz。只有接收端在 `codecs` 裡宣告 `opus` 時才能用。
    Opus,
}

/// 鏡像音訊格式。每個音訊封包的負載是一段連續的樣本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
}

/// 播放狀態，用於接收端回報進度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlaybackState {
    Idle,
    Buffering,
    Playing,
    Paused,
    Ended,
    Error,
}

/// PLAYBACK_CTRL 的動作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlaybackAction {
    Play,
    Pause,
    Seek {
        position_ms: u64,
    },
    Stop,
    /// 0..=100
    SetVolume {
        volume: u8,
    },
}

/// 控制通道上的所有訊息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ControlMessage {
    /// 發送端連線後送出的第一則訊息。
    Hello {
        #[serde(flatten)]
        peer: PeerInfo,
        /// 先前配對取得的 Token。接收端認得時直接放行，不必再按允許或輸入 PIN。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// 接收端對 HELLO 的回覆。
    HelloAck {
        #[serde(flatten)]
        peer: PeerInfo,
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 接收端要求輸入電視上顯示的 4 位數 PIN（規格書 3.2）。
    ///
    /// 在 HELLO 之後、HELLO_ACK 之前送出；發送端回 [`ControlMessage::PairPin`]。
    /// 錯誤時會再送一次並把 `retry` 設為 `true`，次數用完就回拒絕的 HELLO_ACK。
    PairPinRequired {
        attempts_left: u8,
        #[serde(default)]
        retry: bool,
    },
    /// 發送端輸入的 PIN。
    PairPin { pin: String },
    /// 發送端要求開始即時鏡像（Phase 2）。
    ///
    /// 接收端準備好解碼器後回 [`ControlMessage::MirrorReady`]，告訴發送端媒體通道的埠號，
    /// 由發送端主動連過去。這樣電腦端不必開放連入連線，Windows 防火牆不會擋。
    StartMirror {
        /// 實際編碼的畫面寬高（偶數）。
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        bitrate_bps: u64,
        /// 沒有音訊時省略。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio: Option<AudioFormat>,
    },
    /// 接收端已準備好，媒體通道在這個 TCP 埠等待發送端連線。
    MirrorReady { media_port: u16 },
    /// 停止鏡像；雙方都可以送。
    StopMirror {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 接收端要求補發關鍵幀。
    RequestIdr,
    /// 接收端回報這段時間因為來不及解碼而丟掉的影格數（規格書 3.3 動態降碼率）。
    MirrorFeedback { dropped_frames: u32 },
    /// 推送本地影片。
    CastMedia {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle_url: Option<String>,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// 從哪個位置開始播放。
        #[serde(default)]
        start_position_ms: u64,
    },
    /// 遙控指令。
    PlaybackCtrl(PlaybackAction),
    /// 接收端回報播放進度（「即時同步播放進度」）。
    PlaybackStatus {
        state: PlaybackState,
        position_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        volume: u8,
    },
    /// 心跳，每 3 秒一次。帶 `seq` 時對方要回 [`ControlMessage::HeartbeatAck`]，用來量來回延遲。
    Heartbeat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
    /// 心跳回應。
    HeartbeatAck { seq: u64 },
    /// 主動結束連線。
    Bye {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("control frame too large: {0} bytes (max {MAX_CONTROL_FRAME})")]
    TooLarge(usize),
    #[error("invalid control message: {0}")]
    Json(#[from] serde_json::Error),
}

impl ControlMessage {
    /// 編碼為含長度前綴的位元組。
    pub fn encode_frame(&self) -> Result<Vec<u8>, FrameError> {
        let body = serde_json::to_vec(self)?;
        if body.len() > MAX_CONTROL_FRAME {
            return Err(FrameError::TooLarge(body.len()));
        }
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// 解碼 JSON 本文（不含長度前綴）。
    pub fn decode_body(body: &[u8]) -> Result<Self, FrameError> {
        Ok(serde_json::from_slice(body)?)
    }
}

/// 檢查長度前綴是否合法。
pub fn check_frame_len(len: u32) -> Result<usize, FrameError> {
    let len = len as usize;
    if len > MAX_CONTROL_FRAME {
        Err(FrameError::TooLarge(len))
    } else {
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> PeerInfo {
        PeerInfo {
            protocol_version: 1,
            device_id: "id-1".into(),
            device_name: "Test".into(),
            codecs: vec!["h264".into()],
            max_res: "1920x1080@60".into(),
        }
    }

    #[test]
    fn json_shape_is_stable() {
        let msg = ControlMessage::PlaybackCtrl(PlaybackAction::Seek {
            position_ms: 90_000,
        });
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"type":"PLAYBACK_CTRL","action":"SEEK","position_ms":90000}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlMessage::Heartbeat { seq: None }).unwrap(),
            r#"{"type":"HEARTBEAT"}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>(r#"{"type":"HEARTBEAT"}"#).unwrap(),
            ControlMessage::Heartbeat { seq: None }
        );
        assert_eq!(
            serde_json::to_string(&ControlMessage::HeartbeatAck { seq: 7 }).unwrap(),
            r#"{"type":"HEARTBEAT_ACK","seq":7}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>(r#"{"type":"STOP_MIRROR"}"#).unwrap(),
            ControlMessage::StopMirror { reason: None }
        );
        let start = ControlMessage::StartMirror {
            width: 1280,
            height: 720,
            fps: 30,
            codec: VideoCodec::H264,
            bitrate_bps: 6_000_000,
            audio: Some(AudioFormat {
                codec: AudioCodec::PcmS16le,
                sample_rate: 48_000,
                channels: 2,
            }),
        };
        assert_eq!(
            serde_json::to_string(&start).unwrap(),
            r#"{"type":"START_MIRROR","width":1280,"height":720,"fps":30,"codec":"h264","bitrate_bps":6000000,"audio":{"codec":"pcm_s16le","sample_rate":48000,"channels":2}}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlMessage::PairPinRequired {
                attempts_left: 3,
                retry: false
            })
            .unwrap(),
            r#"{"type":"PAIR_PIN_REQUIRED","attempts_left":3,"retry":false}"#
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>(r#"{"type":"PAIR_PIN","pin":"0427"}"#).unwrap(),
            ControlMessage::PairPin { pin: "0427".into() }
        );
        assert_eq!(
            serde_json::to_string(&ControlMessage::MirrorFeedback { dropped_frames: 4 }).unwrap(),
            r#"{"type":"MIRROR_FEEDBACK","dropped_frames":4}"#
        );
        let hello = ControlMessage::Hello {
            peer: peer(),
            token: None,
        };
        let v: serde_json::Value = serde_json::to_value(&hello).unwrap();
        assert_eq!(v["type"], "HELLO");
        assert_eq!(v["device_name"], "Test");
    }

    #[test]
    fn frame_roundtrip() {
        let msgs = vec![
            ControlMessage::Hello {
                peer: peer(),
                token: Some("t".into()),
            },
            ControlMessage::HelloAck {
                peer: peer(),
                accepted: true,
                token: None,
                reason: None,
            },
            ControlMessage::StartMirror {
                width: 1920,
                height: 1080,
                fps: 60,
                codec: VideoCodec::H264,
                bitrate_bps: 12_000_000,
                audio: Some(AudioFormat {
                    codec: AudioCodec::PcmS16le,
                    sample_rate: 48_000,
                    channels: 2,
                }),
            },
            ControlMessage::MirrorReady { media_port: 5000 },
            ControlMessage::StopMirror { reason: None },
            ControlMessage::RequestIdr,
            ControlMessage::CastMedia {
                url: "http://192.168.1.2:8080/media/abc".into(),
                subtitle_url: Some("http://192.168.1.2:8080/media/def".into()),
                title: "movie.mkv".into(),
                duration_ms: None,
                start_position_ms: 0,
            },
            ControlMessage::PlaybackCtrl(PlaybackAction::SetVolume { volume: 40 }),
            ControlMessage::PlaybackStatus {
                state: PlaybackState::Playing,
                position_ms: 1000,
                duration_ms: Some(5000),
                volume: 40,
            },
            ControlMessage::Heartbeat { seq: Some(3) },
            ControlMessage::HeartbeatAck { seq: 3 },
            ControlMessage::Bye { reason: None },
        ];
        for msg in msgs {
            let frame = msg.encode_frame().unwrap();
            let len = u32::from_be_bytes(frame[..4].try_into().unwrap());
            assert_eq!(check_frame_len(len).unwrap(), frame.len() - 4);
            assert_eq!(ControlMessage::decode_body(&frame[4..]).unwrap(), msg);
        }
    }

    #[test]
    fn rejects_oversized_len() {
        assert!(check_frame_len(MAX_CONTROL_FRAME as u32 + 1).is_err());
    }
}
