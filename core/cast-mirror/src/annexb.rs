//! 把硬體編碼器輸出的 Annex-B 位元流拆成「參數集」與「影格」兩個封包，
//! 格式跟 [`crate::video::OpenH264Encoder`] 送出的一樣，電視端不用分辨是誰編的。

use cast_core::media::MediaPacket;
use cast_protocol::control::VideoCodec;
use cast_protocol::media::{StreamType, FLAG_CODEC_CONFIG, FLAG_KEYFRAME};

/// 逐一列出 Annex-B 位元流中的 NAL（含起始碼）。
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            // 4 位元組起始碼 00 00 00 01 從前一個 0 算起。
            let s = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push(s);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(data.len());
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// NAL 標頭的第一個位元組（跳過起始碼）。
fn header(nal: &[u8]) -> Option<u8> {
    let mut i = 0;
    while i < nal.len() && nal[i] == 0 {
        i += 1;
    }
    // 跳過起始碼最後的 0x01。
    nal.get(i + 1).copied().filter(|_| nal.get(i) == Some(&1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Config,
    Keyframe,
    Other,
}

fn kind(codec: VideoCodec, nal: &[u8]) -> Kind {
    let Some(h) = header(nal) else {
        return Kind::Other;
    };
    match codec {
        VideoCodec::H264 => match h & 0x1F {
            7 | 8 => Kind::Config,
            5 => Kind::Keyframe,
            _ => Kind::Other,
        },
        VideoCodec::Hevc => match (h >> 1) & 0x3F {
            32..=34 => Kind::Config,   // VPS / SPS / PPS
            16..=21 => Kind::Keyframe, // IRAP（IDR、CRA、BLA）
            _ => Kind::Other,
        },
    }
}

/// 拆封包。關鍵影格沒附參數集時補上 `cached`；看到新的參數集就更新 `cached`。
pub fn packetize(
    codec: VideoCodec,
    data: &[u8],
    keyframe_hint: bool,
    timestamp_us: u64,
    cached: &mut Vec<u8>,
) -> Vec<MediaPacket> {
    let mut config = Vec::new();
    let mut frame = Vec::new();
    let mut keyframe = keyframe_hint;
    for nal in nal_units(data) {
        match kind(codec, nal) {
            Kind::Config => config.extend_from_slice(nal),
            Kind::Keyframe => {
                keyframe = true;
                frame.extend_from_slice(nal);
            }
            Kind::Other => frame.extend_from_slice(nal),
        }
    }
    if !config.is_empty() {
        cached.clone_from(&config);
    } else if keyframe && !cached.is_empty() {
        config.clone_from(cached);
    }
    let mut out = Vec::with_capacity(2);
    if !config.is_empty() {
        out.push(MediaPacket {
            stream_type: StreamType::Video,
            flags: FLAG_CODEC_CONFIG,
            timestamp_us,
            payload: config,
        });
    }
    if !frame.is_empty() {
        out.push(MediaPacket {
            stream_type: StreamType::Video,
            flags: if keyframe { FLAG_KEYFRAME } else { 0 },
            timestamp_us,
            payload: frame,
        });
    }
    out
}

/// 把 I420（Y、U、V 三個平面）轉成硬體編碼器要的 NV12（Y 加 UV 交錯）。
pub fn i420_to_nv12(i420: &[u8], width: usize, height: usize, out: &mut Vec<u8>) {
    let y_len = width * height;
    let c_len = (width / 2) * (height / 2);
    out.clear();
    out.reserve(y_len + 2 * c_len);
    out.extend_from_slice(&i420[..y_len]);
    let (u, v) = i420[y_len..y_len + 2 * c_len].split_at(c_len);
    for (a, b) in u.iter().zip(v) {
        out.push(*a);
        out.push(*b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_h264_and_caches_parameter_sets() {
        let idr = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 0, 1, 0x68, 3, // PPS
            0, 0, 1, 0x65, 9, 9, 0, 0, 3, 1, // IDR（含防偽 00 00 03）
        ];
        let mut cache = Vec::new();
        let p = packetize(VideoCodec::H264, &idr, false, 5, &mut cache);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].flags, FLAG_CODEC_CONFIG);
        assert_eq!(
            p[0].payload,
            vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]
        );
        assert_eq!(p[1].flags, FLAG_KEYFRAME);
        assert_eq!(p[1].payload, vec![0, 0, 1, 0x65, 9, 9, 0, 0, 3, 1]);

        // 後來的 IDR 沒帶 SPS/PPS 也會補上。
        let p = packetize(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x65, 7],
            false,
            6,
            &mut cache,
        );
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].payload, cache);

        // 一般影格只有一個封包。
        let p = packetize(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x41, 7],
            false,
            7,
            &mut cache,
        );
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].flags, 0);
    }

    #[test]
    fn recognises_hevc_irap_and_parameter_sets() {
        let data = [
            0, 0, 0, 1, 0x40, 1, // VPS (32)
            0, 0, 0, 1, 0x42, 1, // SPS (33)
            0, 0, 0, 1, 0x44, 1, // PPS (34)
            0, 0, 0, 1, 0x26, 1, 0xAA, // IDR_W_RADL (19)
        ];
        let mut cache = Vec::new();
        let p = packetize(VideoCodec::Hevc, &data, false, 0, &mut cache);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].payload.len(), 18);
        assert_eq!(p[1].flags, FLAG_KEYFRAME);
        let p = packetize(VideoCodec::Hevc, &[0, 0, 1, 0x02, 1], false, 1, &mut cache);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].flags, 0);
    }

    #[test]
    fn converts_i420_to_nv12() {
        // 2x2：Y 四個、U 一個、V 一個。
        let mut out = Vec::new();
        i420_to_nv12(&[1, 2, 3, 4, 10, 20], 2, 2, &mut out);
        assert_eq!(out, vec![1, 2, 3, 4, 10, 20]);
        let mut out = Vec::new();
        i420_to_nv12(
            &[0; 16]
                .iter()
                .copied()
                .chain([1, 2, 3, 4])
                .chain([5, 6, 7, 8])
                .collect::<Vec<_>>(),
            4,
            4,
            &mut out,
        );
        assert_eq!(&out[16..], &[1, 5, 2, 6, 3, 7, 4, 8]);
    }
}
