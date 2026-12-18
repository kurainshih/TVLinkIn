//! H.264 編碼。
//!
//! 每個關鍵幀前的 SPS/PPS 會拆成一個帶 [`FLAG_CODEC_CONFIG`] 的封包，
//! 電視端把它當成 MediaCodec 的 `BUFFER_FLAG_CODEC_CONFIG` 送進解碼器；
//! 其餘 NAL 合成一個封包（Annex-B，含起始碼）。

use cast_core::media::MediaPacket;
use cast_protocol::media::{StreamType, FLAG_CODEC_CONFIG, FLAG_KEYFRAME};
use openh264::encoder::{
    BitRate, Complexity, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode,
    SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use openh264::OpenH264API;

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("H.264 encoder error: {0}")]
    Codec(String),
    #[error("frame size {got} does not match {width}x{height} I420")]
    BadFrame { got: usize, width: u32, height: u32 },
}

/// 編碼參數。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

/// 影像編碼器介面，之後的硬體編碼器也實作這個。
pub trait Encoder: Send {
    /// 編碼一張 I420 畫面，回傳要送出的封包（可能為空：編碼器略過這一幀）。
    fn encode(
        &mut self,
        i420: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<MediaPacket>, EncodeError>;

    /// 動態調整碼率（規格書 3.3「動態下調位元率」）。
    fn set_bitrate(&mut self, bps: u32);
}

/// OpenH264 軟體編碼器，設定為螢幕內容、即時、無 B 幀。
pub struct OpenH264Encoder {
    config: VideoConfig,
    inner: openh264::encoder::Encoder,
    first: bool,
}

impl OpenH264Encoder {
    pub fn new(config: VideoConfig) -> Result<Self, EncodeError> {
        Ok(Self {
            config,
            inner: build(config)?,
            first: true,
        })
    }
}

fn build(c: VideoConfig) -> Result<openh264::encoder::Encoder, EncodeError> {
    let fps = c.fps.clamp(1, 120);
    let cfg = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(c.bitrate_bps.max(100_000)))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        // 每 2 秒一個關鍵幀，電視中途加入或掉封包時很快就能恢復畫面。
        .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 2))
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .complexity(Complexity::Low)
        .skip_frames(true)
        .vui(VuiConfig::bt709())
        .num_threads(0);
    openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| EncodeError::Codec(e.to_string()))
}

impl Encoder for OpenH264Encoder {
    fn encode(
        &mut self,
        i420: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<MediaPacket>, EncodeError> {
        let (w, h) = (self.config.width as usize, self.config.height as usize);
        let y_len = w * h;
        let c_len = (w / 2) * (h / 2);
        if i420.len() != y_len + 2 * c_len {
            return Err(EncodeError::BadFrame {
                got: i420.len(),
                width: self.config.width,
                height: self.config.height,
            });
        }
        if force_keyframe || self.first {
            self.inner.force_intra_frame();
            self.first = false;
        }
        let yuv = YUVSlices::new(
            (
                &i420[..y_len],
                &i420[y_len..y_len + c_len],
                &i420[y_len + c_len..],
            ),
            (w, h),
            (w, w / 2, w / 2),
        );
        let bs = self
            .inner
            .encode_at(&yuv, openh264::Timestamp::from_millis(timestamp_us / 1000))
            .map_err(|e| EncodeError::Codec(e.to_string()))?;
        let keyframe = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        if matches!(bs.frame_type(), FrameType::Skip | FrameType::Invalid) {
            return Ok(Vec::new());
        }
        let mut config = Vec::new();
        let mut frame = Vec::new();
        for l in 0..bs.num_layers() {
            let Some(layer) = bs.layer(l) else { continue };
            for n in 0..layer.nal_count() {
                let Some(nal) = layer.nal_unit(n) else {
                    continue;
                };
                match nal_type(nal) {
                    Some(7 | 8) => config.extend_from_slice(nal),
                    _ => frame.extend_from_slice(nal),
                }
            }
        }
        Ok(packets(config, frame, keyframe, timestamp_us))
    }

    fn set_bitrate(&mut self, bps: u32) {
        if bps == self.config.bitrate_bps {
            return;
        }
        let config = VideoConfig {
            bitrate_bps: bps,
            ..self.config
        };
        match build(config) {
            Ok(enc) => {
                self.inner = enc;
                self.config = config;
                self.first = true;
            }
            Err(e) => tracing::warn!(error = %e, "cannot change bitrate"),
        }
    }
}

fn packets(config: Vec<u8>, frame: Vec<u8>, keyframe: bool, ts: u64) -> Vec<MediaPacket> {
    let mut out = Vec::with_capacity(2);
    if !config.is_empty() {
        out.push(MediaPacket {
            stream_type: StreamType::Video,
            flags: FLAG_CODEC_CONFIG,
            timestamp_us: ts,
            payload: config,
        });
    }
    if !frame.is_empty() {
        out.push(MediaPacket {
            stream_type: StreamType::Video,
            flags: if keyframe { FLAG_KEYFRAME } else { 0 },
            timestamp_us: ts,
            payload: frame,
        });
    }
    out
}

/// Annex-B NAL 的類型（跳過 3 或 4 位元組起始碼）。
pub fn nal_type(nal: &[u8]) -> Option<u8> {
    let body = if nal.starts_with(&[0, 0, 0, 1]) {
        &nal[4..]
    } else if nal.starts_with(&[0, 0, 1]) {
        &nal[3..]
    } else {
        nal
    };
    body.first().map(|b| b & 0x1F)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::TestPattern;
    use crate::scale::BgraToI420;

    #[test]
    fn nal_types() {
        assert_eq!(nal_type(&[0, 0, 0, 1, 0x67, 1]), Some(7));
        assert_eq!(nal_type(&[0, 0, 1, 0x68]), Some(8));
        assert_eq!(nal_type(&[0x65]), Some(5));
        assert_eq!(nal_type(&[0, 0, 0, 1]), None);
    }

    #[test]
    fn first_frame_has_config_and_keyframe_then_decodes() {
        let cfg = VideoConfig {
            width: 320,
            height: 180,
            fps: 30,
            bitrate_bps: 1_000_000,
        };
        let mut enc = OpenH264Encoder::new(cfg).unwrap();
        let mut pattern = TestPattern::new(320, 180);
        let mut conv = BgraToI420::new(320, 180, 320, 180);
        let mut i420 = Vec::new();
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let mut decoded = 0;
        for i in 0..30u64 {
            let frame = pattern.next_frame();
            conv.convert(frame, 320 * 4, &mut i420);
            let pkts = enc.encode(&i420, i * 33_333, false).unwrap();
            if i == 0 {
                assert_eq!(pkts.len(), 2, "SPS/PPS + IDR");
                assert_eq!(pkts[0].flags, FLAG_CODEC_CONFIG);
                assert_eq!(pkts[1].flags, FLAG_KEYFRAME);
            }
            for p in pkts {
                if let Ok(Some(_)) = dec.decode(&p.payload) {
                    decoded += 1;
                }
            }
        }
        assert!(decoded >= 25, "decoded {decoded} frames");

        // 要求關鍵幀時下一幀就是 IDR，並重新附上 SPS/PPS。
        let frame = pattern.next_frame();
        conv.convert(frame, 320 * 4, &mut i420);
        let pkts = enc.encode(&i420, 31 * 33_333, true).unwrap();
        assert!(pkts.iter().any(|p| p.flags == FLAG_CODEC_CONFIG));
        assert!(pkts.iter().any(|p| p.flags == FLAG_KEYFRAME));
    }

    #[test]
    fn rejects_wrong_frame_size() {
        let mut enc = OpenH264Encoder::new(VideoConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_bps: 500_000,
        })
        .unwrap();
        assert!(enc.encode(&[0; 10], 0, false).is_err());
    }
}
