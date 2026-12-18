//! 系統聲音的封包化：浮點或 16-bit 樣本 → 立體聲 16-bit PCM，每 10 ms 一包。

use cast_core::media::MediaPacket;
use cast_protocol::control::{AudioCodec, AudioFormat};
use cast_protocol::media::StreamType;

use crate::{Clock, PacketSink};

/// 每包長度（毫秒）。越短延遲越低，但封包數越多。
pub const CHUNK_MS: u32 = 10;
/// 輸出聲道數，固定立體聲。
pub const OUT_CHANNELS: u8 = 2;

/// 把擷取回呼給的樣本切成固定長度的音訊封包。
pub struct AudioPacketizer {
    sample_rate: u32,
    in_channels: usize,
    chunk_frames: usize,
    buf: Vec<u8>,
    /// 目前緩衝區第一個樣本的時間。
    buf_start_us: Option<u64>,
    clock: Clock,
}

impl AudioPacketizer {
    pub fn new(sample_rate: u32, in_channels: u16, clock: Clock) -> Self {
        let chunk_frames = (sample_rate * CHUNK_MS / 1000).max(1) as usize;
        Self {
            sample_rate,
            in_channels: usize::from(in_channels.max(1)),
            chunk_frames,
            buf: Vec::with_capacity(chunk_frames * 4 * 2),
            buf_start_us: None,
            clock,
        }
    }

    /// 送給電視的格式。
    pub fn format(&self) -> AudioFormat {
        AudioFormat {
            codec: AudioCodec::PcmS16le,
            sample_rate: self.sample_rate,
            channels: OUT_CHANNELS,
        }
    }

    /// 加入交錯的浮點樣本（-1.0..=1.0）。
    pub fn push_f32(&mut self, samples: &[f32], sink: &impl PacketSink) {
        self.push(
            samples,
            |s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16,
            sink,
        );
    }

    /// 加入交錯的 16-bit 樣本。
    pub fn push_i16(&mut self, samples: &[i16], sink: &impl PacketSink) {
        self.push(samples, |s| s, sink);
    }

    fn push<T: Copy>(&mut self, samples: &[T], to_i16: impl Fn(T) -> i16, sink: &impl PacketSink) {
        let ch = self.in_channels;
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }
        // 這批樣本的開頭時間：以「現在」往回推這批的長度。
        let batch_us = frames as u64 * 1_000_000 / u64::from(self.sample_rate);
        let batch_start = self.clock.now_us().saturating_sub(batch_us);
        for f in 0..frames {
            if self.buf.is_empty() {
                let offset = f as u64 * 1_000_000 / u64::from(self.sample_rate);
                self.buf_start_us = Some(batch_start + offset);
            }
            let frame = &samples[f * ch..(f + 1) * ch];
            let (l, r) = match ch {
                1 => (to_i16(frame[0]), to_i16(frame[0])),
                _ => (to_i16(frame[0]), to_i16(frame[1])),
            };
            self.buf.extend_from_slice(&l.to_le_bytes());
            self.buf.extend_from_slice(&r.to_le_bytes());
            if self.buf.len() == self.chunk_frames * 4 {
                let payload =
                    std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_frames * 4));
                // 音訊丟了就丟了，不必補，所以不管結果。
                let _ = sink.send(MediaPacket {
                    stream_type: StreamType::Audio,
                    flags: 0,
                    timestamp_us: self.buf_start_us.take().unwrap_or(batch_start),
                    payload,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_core::mirror::SendOutcome;
    use std::sync::{Arc, Mutex};

    #[derive(Default, Clone)]
    struct Mem(Arc<Mutex<Vec<MediaPacket>>>);
    impl PacketSink for Mem {
        fn send(&self, p: MediaPacket) -> SendOutcome {
            self.0.lock().unwrap().push(p);
            SendOutcome::Queued
        }
        fn take_keyframe_request(&self) -> bool {
            false
        }
    }

    #[test]
    fn chunks_into_10ms_stereo_s16() {
        let sink = Mem::default();
        let mut p = AudioPacketizer::new(48_000, 2, Clock::start());
        // 25 ms 的立體聲：兩包完整 + 5 ms 留在緩衝區
        let samples: Vec<f32> = (0..1200 * 2)
            .map(|i| if i % 2 == 0 { 0.5 } else { -1.0 })
            .collect();
        p.push_f32(&samples, &sink);
        let pkts = sink.0.lock().unwrap();
        assert_eq!(pkts.len(), 2);
        assert_eq!(pkts[0].payload.len(), 480 * 4);
        assert_eq!(pkts[0].stream_type, StreamType::Audio);
        let l = i16::from_le_bytes([pkts[0].payload[0], pkts[0].payload[1]]);
        let r = i16::from_le_bytes([pkts[0].payload[2], pkts[0].payload[3]]);
        assert_eq!((l, r), (16_384, -32_767));
        assert!(pkts[1].timestamp_us >= pkts[0].timestamp_us);
        assert_eq!(p.format().channels, 2);
    }

    #[test]
    fn mono_and_surround_become_stereo() {
        let sink = Mem::default();
        let mut mono = AudioPacketizer::new(48_000, 1, Clock::start());
        mono.push_i16(&vec![100; 480], &sink);
        let mut six = AudioPacketizer::new(48_000, 6, Clock::start());
        let surround: Vec<i16> = (0..480 * 6).map(|i| (i % 6) as i16).collect();
        six.push_i16(&surround, &sink);
        let pkts = sink.0.lock().unwrap();
        assert_eq!(pkts.len(), 2);
        assert_eq!(&pkts[0].payload[..4], &[100, 0, 100, 0]);
        assert_eq!(&pkts[1].payload[..4], &[0, 0, 1, 0]);
    }
}
