//! Opus 聲音壓縮（規格書 3.3）：把每 10 ms 的立體聲 PCM 壓成一個 Opus 封包，
//! 48 kHz 立體聲從約 1.5 Mbps 降到 128 kbps。

use cast_mirror::audio::ChunkEncoder;

/// 立體聲的目標碼率。
#[cfg(feature = "opus")]
const BITRATE_BPS: i32 = 128_000;

/// 這個版本有沒有 Opus。
pub fn available() -> bool {
    cfg!(feature = "opus")
}

/// 建立 Opus 編碼器；取樣率必須是 Opus 支援的。
#[cfg(feature = "opus")]
pub fn create(sample_rate: u32) -> Result<Box<dyn ChunkEncoder>, String> {
    use opus::{Application, Bitrate, Channels, Encoder};

    if !cast_mirror::audio::OPUS_SAMPLE_RATES.contains(&sample_rate) {
        return Err(format!("取樣率 {sample_rate} Hz 不能用 Opus"));
    }
    let mut enc = Encoder::new(sample_rate, Channels::Stereo, Application::LowDelay)
        .map_err(|e| e.to_string())?;
    enc.set_bitrate(Bitrate::Bits(BITRATE_BPS))
        .map_err(|e| e.to_string())?;
    Ok(Box::new(OpusChunk { enc }))
}

#[cfg(not(feature = "opus"))]
pub fn create(_sample_rate: u32) -> Result<Box<dyn ChunkEncoder>, String> {
    Err("這個版本沒有 Opus".into())
}

#[cfg(feature = "opus")]
struct OpusChunk {
    enc: opus::Encoder,
}

#[cfg(feature = "opus")]
impl ChunkEncoder for OpusChunk {
    fn codec(&self) -> cast_protocol::control::AudioCodec {
        cast_protocol::control::AudioCodec::Opus
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        // 單一 Opus 封包最大 1275 位元組。
        self.enc.encode_vec(pcm, 1_500).map_err(|e| e.to_string())
    }
}

#[cfg(all(test, feature = "opus"))]
mod tests {
    use super::*;

    #[test]
    fn encodes_10ms_stereo_and_decodes_back() {
        let mut enc = create(48_000).unwrap();
        let pcm: Vec<i16> = (0..480)
            .flat_map(|i| {
                let s =
                    ((i as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                [s, s]
            })
            .collect();
        let packet = enc.encode(&pcm).unwrap();
        assert!(!packet.is_empty() && packet.len() < 400, "{}", packet.len());

        let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut out = vec![0i16; 960 * 2];
        let frames = dec.decode(&packet, &mut out, false).unwrap();
        assert_eq!(frames, 480);
    }

    #[test]
    fn rejects_44100() {
        assert!(create(44_100).is_err());
    }
}
