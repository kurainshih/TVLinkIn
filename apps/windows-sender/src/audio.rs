//! 系統聲音擷取（規格書 4.2：WASAPI loopback）。
//!
//! cpal 把「預設輸出裝置」當成輸入裝置開啟時，WASAPI 會自動切成 loopback，
//! 也就是錄下電腦正在播放的聲音。串流放在獨立執行緒上保持存活。

use cast_core::mirror::MediaSink;
use cast_mirror::audio::AudioPacketizer;
use cast_mirror::Clock;

/// 預設輸出裝置的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl LoopbackFormat {
    /// 依這個格式建立分包器（送出的一律是 16-bit 立體聲）。
    pub fn packetizer(self, clock: Clock) -> AudioPacketizer {
        AudioPacketizer::new(self.sample_rate, self.channels, clock)
    }
}

/// 查詢目前預設輸出裝置的格式。
pub fn probe() -> Result<LoopbackFormat, String> {
    imp::probe()
}

/// 進行中的聲音擷取；[`LoopbackAudio::stop`] 或 drop 時停止。
pub struct LoopbackAudio {
    inner: Option<imp::Loopback>,
}

impl LoopbackAudio {
    pub fn start(packetizer: AudioPacketizer, sink: MediaSink) -> Result<Self, String> {
        imp::Loopback::start(packetizer, sink).map(|l| Self { inner: Some(l) })
    }

    pub fn stop(mut self) {
        if let Some(l) = self.inner.take() {
            l.stop();
        }
    }
}

impl Drop for LoopbackAudio {
    fn drop(&mut self) {
        if let Some(l) = self.inner.take() {
            l.stop();
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use cast_core::mirror::MediaSink;
    use cast_mirror::audio::AudioPacketizer;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    use super::LoopbackFormat;

    fn device() -> Result<cpal::Device, String> {
        cpal::default_host()
            .default_output_device()
            .ok_or_else(|| "找不到播放裝置".to_string())
    }

    pub fn probe() -> Result<LoopbackFormat, String> {
        let config = device()?
            .default_output_config()
            .map_err(|e| format!("讀不到播放裝置格式：{e}"))?;
        Ok(LoopbackFormat {
            sample_rate: config.sample_rate(),
            channels: config.channels(),
        })
    }

    pub struct Loopback {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Loopback {
        pub fn start(packetizer: AudioPacketizer, sink: MediaSink) -> Result<Self, String> {
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::channel();
            let flag = stop.clone();
            let thread = std::thread::Builder::new()
                .name("mirror-loopback".into())
                .spawn(move || run(packetizer, sink, flag, ready_tx))
                .map_err(|e| e.to_string())?;
            match ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(Self {
                    stop,
                    thread: Some(thread),
                }),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    stop.store(true, Ordering::Relaxed);
                    Err("開啟系統聲音逾時".into())
                }
            }
        }

        pub fn stop(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn run(
        packetizer: AudioPacketizer,
        sink: MediaSink,
        stop: Arc<AtomicBool>,
        ready: mpsc::Sender<Result<(), String>>,
    ) {
        let stream = match build(packetizer, sink) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        if let Err(e) = stream.play() {
            let _ = ready.send(Err(format!("無法開始錄製系統聲音：{e}")));
            return;
        }
        let _ = ready.send(Ok(()));
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(stream);
    }

    fn build(mut p: AudioPacketizer, sink: MediaSink) -> Result<cpal::Stream, String> {
        let device = device()?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("讀不到播放裝置格式：{e}"))?;
        let config = supported.config();
        let on_error = |e| tracing::warn!("loopback stream error: {e}");
        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| p.push_f32(data, &sink),
                on_error,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| p.push_i16(data, &sink),
                on_error,
                None,
            ),
            other => return Err(format!("不支援的聲音格式：{other:?}")),
        };
        stream.map_err(|e| format!("無法錄製系統聲音：{e}"))
    }
}

#[cfg(not(windows))]
mod imp {
    use cast_core::mirror::MediaSink;
    use cast_mirror::audio::AudioPacketizer;

    use super::LoopbackFormat;

    pub fn probe() -> Result<LoopbackFormat, String> {
        Err("只有 Windows 能錄製系統聲音".into())
    }

    pub struct Loopback;

    impl Loopback {
        pub fn start(_: AudioPacketizer, _: MediaSink) -> Result<Self, String> {
            Err("只有 Windows 能錄製系統聲音".into())
        }

        pub fn stop(self) {}
    }
}
