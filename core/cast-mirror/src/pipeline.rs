//! 影像編碼執行緒。
//!
//! 擷取端（WGC 回呼）只把最新一幀複製進來就返回；編碼執行緒依目標 FPS 取最新的一幀
//! 縮放、編碼、送出。來不及編碼的舊畫面直接被新畫面蓋掉，延遲不會累積。
//!
//! Windows 的畫面擷取只在畫面有變化時才給新幀，所以畫面靜止時這裡會每 0.5 秒重送
//! 上一幀，收到補關鍵幀的要求時也會立刻用上一幀編一個關鍵幀。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cast_core::mirror::SendOutcome;

use crate::scale::BgraToI420;
use crate::video::{EncodeError, Encoder, OpenH264Encoder, VideoConfig};
use crate::{Clock, PacketSink};

/// 畫面靜止時多久重送一次上一幀。
const IDLE_REFRESH: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Slot {
    /// 尚未編碼的最新一幀。
    pending: Option<RawFrame>,
    /// 可以重複使用的緩衝區。
    spare: Vec<u8>,
    force_keyframe: bool,
    bitrate: Option<u32>,
    stop: bool,
}

/// 一張 BGRA 畫面。
#[derive(Debug, Default)]
struct RawFrame {
    data: Vec<u8>,
    width: u32,
    height: u32,
    stride: usize,
    captured_at: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
    closed: AtomicBool,
    frames: AtomicU64,
    encode_us: AtomicU64,
}

/// 目前的編碼狀況。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineStats {
    pub frames_encoded: u64,
    /// 最近一幀的轉換加編碼時間。
    pub last_encode_us: u64,
}

/// 影像編碼執行緒的把手；drop 時會停止執行緒。
pub struct VideoPipeline {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    /// 用 OpenH264 編碼並送到 `sink`。
    pub fn start<S: PacketSink>(
        config: VideoConfig,
        sink: S,
        clock: Clock,
    ) -> Result<Self, EncodeError> {
        let encoder = OpenH264Encoder::new(config)?;
        Ok(Self::with_encoder(config, Box::new(encoder), sink, clock))
    }

    pub fn with_encoder<S: PacketSink>(
        config: VideoConfig,
        encoder: Box<dyn Encoder>,
        sink: S,
        clock: Clock,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("mirror-encode".into())
            .spawn(move || run(worker, config, encoder, sink, clock))
            .expect("spawn encoder thread");
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// 交一張 BGRA 畫面（每列 `stride` 位元組）。會複製資料，呼叫端的緩衝區可以馬上重用。
    pub fn submit_bgra(&self, data: &[u8], width: u32, height: u32, stride: usize) {
        self.submit_with(width, height, stride, |buf| {
            buf.clear();
            buf.extend_from_slice(data);
        });
    }

    /// 交一張畫面，由 `fill` 直接寫進內部緩衝區（省一次複製）。
    pub fn submit_with(
        &self,
        width: u32,
        height: u32,
        stride: usize,
        fill: impl FnOnce(&mut Vec<u8>),
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let mut slot = lock(&self.shared.slot);
        let mut buf = match slot.pending.take() {
            Some(old) => old.data,
            None => std::mem::take(&mut slot.spare),
        };
        fill(&mut buf);
        if buf.len() < stride * (height as usize - 1) + width as usize * 4 {
            tracing::warn!(
                len = buf.len(),
                width,
                height,
                stride,
                "frame buffer too small"
            );
            slot.spare = buf;
            return;
        }
        slot.pending = Some(RawFrame {
            data: buf,
            width,
            height,
            stride,
            captured_at: Some(Instant::now()),
        });
        drop(slot);
        self.shared.wake.notify_one();
    }

    /// 下一幀編成關鍵幀（例如電視送來 `REQUEST_IDR`）。
    pub fn request_keyframe(&self) {
        lock(&self.shared.slot).force_keyframe = true;
        self.shared.wake.notify_one();
    }

    /// 調整碼率。
    pub fn set_bitrate(&self, bps: u32) {
        lock(&self.shared.slot).bitrate = Some(bps);
        self.shared.wake.notify_one();
    }

    /// 媒體通道已經斷線，編碼執行緒已結束。
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> PipelineStats {
        PipelineStats {
            frames_encoded: self.shared.frames.load(Ordering::Relaxed),
            last_encode_us: self.shared.encode_us.load(Ordering::Relaxed),
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        lock(&self.shared.slot).stop = true;
        self.shared.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn run<S: PacketSink>(
    shared: Arc<Shared>,
    config: VideoConfig,
    mut encoder: Box<dyn Encoder>,
    sink: S,
    clock: Clock,
) {
    let interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.clamp(1, 120)));
    let mut next_due = Instant::now();
    let mut current = RawFrame::default();
    let mut have_frame = false;
    let mut last_sent = Instant::now();
    let mut converter: Option<BgraToI420> = None;
    let mut i420 = Vec::new();

    loop {
        // 依 FPS 限速。
        let now = Instant::now();
        if next_due > now {
            std::thread::sleep(next_due - now);
        }

        let (fresh, force, bitrate) = {
            let mut slot = lock(&shared.slot);
            loop {
                if slot.stop {
                    return;
                }
                let refresh_due = have_frame && last_sent.elapsed() >= IDLE_REFRESH;
                if slot.pending.is_some() || (have_frame && slot.force_keyframe) || refresh_due {
                    break;
                }
                let wait = if have_frame {
                    IDLE_REFRESH.saturating_sub(last_sent.elapsed())
                } else {
                    Duration::from_millis(200)
                };
                slot = shared
                    .wake
                    .wait_timeout(slot, wait.max(Duration::from_millis(1)))
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
            let fresh = match slot.pending.take() {
                Some(frame) => {
                    // 用過的緩衝區留給下一次擷取。
                    slot.spare = std::mem::replace(&mut current, frame).data;
                    true
                }
                None => false,
            };
            (
                fresh,
                std::mem::take(&mut slot.force_keyframe),
                slot.bitrate.take(),
            )
        };
        have_frame = true;
        let started = Instant::now();
        next_due = started + interval;

        if let Some(bps) = bitrate {
            encoder.set_bitrate(bps);
        }

        let src = (current.width, current.height);
        if converter.as_ref().map(|c| c.source_size()) != Some(src) {
            converter = Some(BgraToI420::new(src.0, src.1, config.width, config.height));
        }
        let conv = converter.as_mut().expect("converter");
        conv.convert(&current.data, current.stride, &mut i420);

        let ts = if fresh {
            current
                .captured_at
                .map(|t| clock.at_us(t))
                .unwrap_or_else(|| clock.now_us())
        } else {
            clock.now_us()
        };
        let force = force || sink.take_keyframe_request();
        let packets = match encoder.encode(&i420, ts, force) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "encode failed");
                continue;
            }
        };
        shared
            .encode_us
            .store(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        shared.frames.fetch_add(1, Ordering::Relaxed);
        last_sent = Instant::now();
        for p in packets {
            if sink.send(p) == SendOutcome::Closed {
                tracing::info!("media channel closed, stopping encoder");
                shared.closed.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::TestPattern;
    use cast_core::media::MediaPacket;
    use cast_protocol::media::{FLAG_CODEC_CONFIG, FLAG_KEYFRAME};

    #[derive(Clone, Default)]
    struct MemSink {
        packets: Arc<Mutex<Vec<MediaPacket>>>,
        want_key: Arc<AtomicBool>,
    }

    impl PacketSink for MemSink {
        fn send(&self, p: MediaPacket) -> SendOutcome {
            lock(&self.packets).push(p);
            SendOutcome::Queued
        }
        fn take_keyframe_request(&self) -> bool {
            self.want_key.swap(false, Ordering::Relaxed)
        }
    }

    fn wait_for(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn encodes_latest_frames_and_refreshes_keyframe_on_request() {
        let sink = MemSink::default();
        let cfg = VideoConfig {
            width: 320,
            height: 180,
            fps: 30,
            bitrate_bps: 1_000_000,
        };
        let pipe = VideoPipeline::start(cfg, sink.clone(), Clock::start()).unwrap();
        // 來源比輸出大、比例不同，要縮放加黑邊。
        let mut pattern = TestPattern::new(640, 480);
        for _ in 0..10 {
            let f = pattern.next_frame().to_vec();
            pipe.submit_bgra(&f, 640, 480, 640 * 4);
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_for(|| pipe.stats().frames_encoded >= 5);
        {
            let pkts = lock(&sink.packets);
            assert_eq!(pkts[0].flags, FLAG_CODEC_CONFIG);
            assert_eq!(pkts[1].flags, FLAG_KEYFRAME);
            assert!(pkts
                .windows(2)
                .all(|w| w[0].timestamp_us <= w[1].timestamp_us));
        }

        // 沒有新畫面時，補關鍵幀的要求會用上一幀重新編碼。
        let before = lock(&sink.packets).len();
        pipe.request_keyframe();
        wait_for(|| {
            lock(&sink.packets)[before..]
                .iter()
                .any(|p| p.flags == FLAG_KEYFRAME)
        });
        pipe.stop();
    }

    #[test]
    fn idle_screen_is_refreshed() {
        let sink = MemSink::default();
        let cfg = VideoConfig {
            width: 160,
            height: 90,
            fps: 30,
            bitrate_bps: 500_000,
        };
        let pipe = VideoPipeline::start(cfg, sink.clone(), Clock::start()).unwrap();
        let mut pattern = TestPattern::new(160, 90);
        let f = pattern.next_frame().to_vec();
        pipe.submit_bgra(&f, 160, 90, 160 * 4);
        wait_for(|| pipe.stats().frames_encoded >= 3);
        assert!(!pipe.is_closed());
    }
}
