//! 螢幕 / 視窗擷取（規格書 4.2：Windows Graphics Capture）。
//!
//! WGC 的回呼只把最新一張 BGRA 畫面交給 [`VideoPipeline`]，縮放與編碼在編碼執行緒做，
//! 所以擷取不會被編碼拖慢。

use std::sync::Arc;

use cast_mirror::pipeline::VideoPipeline;

/// 可以鏡像的來源。數值是 Win32 的 HMONITOR / HWND。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceId {
    Monitor(isize),
    Window(isize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    pub id: SourceId,
    /// 顯示在下拉選單上的名稱。
    pub label: String,
    pub width: u32,
    pub height: u32,
}

/// 列出所有螢幕（先）與可擷取的視窗（後）。不含 TVLinkIn 自己的視窗。
pub fn list_sources() -> Vec<SourceInfo> {
    imp::list_sources()
}

/// 來源目前的大小；視窗被關掉時回傳 `None`。
pub fn source_size(id: SourceId) -> Option<(u32, u32)> {
    imp::source_size(id)
}

/// 進行中的擷取；[`Capture::stop`] 或 drop 時停止。
pub struct Capture {
    inner: Option<imp::Capture>,
}

impl Capture {
    pub fn start(source: SourceId, pipeline: Arc<VideoPipeline>, fps: u32) -> Result<Self, String> {
        imp::Capture::start(source, pipeline, fps).map(|c| Self { inner: Some(c) })
    }

    /// 來源已經消失（例如視窗被關掉）。
    pub fn is_finished(&self) -> bool {
        self.inner.as_ref().is_none_or(|c| c.is_finished())
    }

    pub fn stop(mut self) {
        if let Some(c) = self.inner.take() {
            c.stop();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(c) = self.inner.take() {
            c.stop();
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use cast_mirror::pipeline::VideoPipeline;
    use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
    use windows_capture::frame::Frame;
    use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window;

    use super::{SourceId, SourceInfo};

    type BoxError = Box<dyn std::error::Error + Send + Sync>;

    pub fn list_sources() -> Vec<SourceInfo> {
        let mut out = Vec::new();
        match Monitor::enumerate() {
            Ok(monitors) => {
                for (i, m) in monitors.into_iter().enumerate() {
                    let (Ok(w), Ok(h)) = (m.width(), m.height()) else {
                        continue;
                    };
                    let name = m
                        .device_string()
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_default();
                    let primary = Monitor::primary().is_ok_and(|p| p == m);
                    let label = format!(
                        "螢幕 {}{}（{w}×{h}）{}",
                        i + 1,
                        if primary { "・主螢幕" } else { "" },
                        if name.is_empty() {
                            String::new()
                        } else {
                            format!(" {name}")
                        }
                    );
                    out.push(SourceInfo {
                        id: SourceId::Monitor(m.as_raw_hmonitor() as isize),
                        label,
                        width: w,
                        height: h,
                    });
                }
            }
            Err(e) => tracing::warn!("enumerate monitors: {e}"),
        }

        let me = std::process::id();
        match Window::enumerate() {
            Ok(windows) => {
                for w in windows {
                    if !w.is_valid() || w.process_id().is_ok_and(|pid| pid == me) {
                        continue;
                    }
                    let Ok(title) = w.title() else { continue };
                    let title = title.trim().to_string();
                    let (Ok(width), Ok(height)) = (w.width(), w.height()) else {
                        continue;
                    };
                    if title.is_empty() || width < 64 || height < 64 {
                        continue;
                    }
                    let process = w.process_name().unwrap_or_default();
                    let label = if process.is_empty() {
                        format!("視窗：{title}")
                    } else {
                        format!("視窗：{title}（{process}）")
                    };
                    out.push(SourceInfo {
                        id: SourceId::Window(w.as_raw_hwnd() as isize),
                        label,
                        width: width as u32,
                        height: height as u32,
                    });
                }
            }
            Err(e) => tracing::warn!("enumerate windows: {e}"),
        }
        out
    }

    pub fn source_size(id: SourceId) -> Option<(u32, u32)> {
        match id {
            SourceId::Monitor(h) => {
                let m = Monitor::from_raw_hmonitor(h as *mut std::ffi::c_void);
                Some((m.width().ok()?, m.height().ok()?))
            }
            SourceId::Window(h) => {
                let w = Window::from_raw_hwnd(h as *mut std::ffi::c_void);
                if !w.is_valid() {
                    return None;
                }
                let (width, height) = (w.width().ok()?, w.height().ok()?);
                (width > 0 && height > 0).then_some((width as u32, height as u32))
            }
        }
    }

    struct Flags {
        pipeline: Arc<VideoPipeline>,
        closed: Arc<AtomicBool>,
    }

    struct Handler {
        pipeline: Arc<VideoPipeline>,
        closed: Arc<AtomicBool>,
    }

    impl GraphicsCaptureApiHandler for Handler {
        type Flags = Flags;
        type Error = BoxError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self {
                pipeline: ctx.flags.pipeline,
                closed: ctx.flags.closed,
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            if self.pipeline.is_closed() {
                control.stop();
                return Ok(());
            }
            let mut buffer = frame.buffer()?;
            let (width, height) = (buffer.width(), buffer.height());
            let stride = buffer.row_pitch() as usize;
            let data = buffer.as_raw_buffer();
            // 只取有效的部分（最後一列不一定補滿 row_pitch）。
            let needed = stride * (height as usize - 1) + width as usize * 4;
            if data.len() >= needed {
                self.pipeline
                    .submit_bgra(&data[..needed], width, height, stride);
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            self.closed.store(true, Ordering::Relaxed);
            Ok(())
        }
    }

    pub struct Capture {
        control: Option<CaptureControl<Handler, BoxError>>,
        closed: Arc<AtomicBool>,
    }

    impl Capture {
        pub fn start(
            source: SourceId,
            pipeline: Arc<VideoPipeline>,
            fps: u32,
        ) -> Result<Self, String> {
            let closed = Arc::new(AtomicBool::new(false));
            let flags = Flags {
                pipeline,
                closed: closed.clone(),
            };
            // 較新的 Windows 才能關掉黃色外框、限制更新頻率；舊版用預設值。
            let border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
                DrawBorderSettings::WithoutBorder
            } else {
                DrawBorderSettings::Default
            };
            let interval =
                if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
                    MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
                        1.0 / f64::from(fps.clamp(1, 120)),
                    ))
                } else {
                    MinimumUpdateIntervalSettings::Default
                };
            let cursor = if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::Default
            };
            let result = match source {
                SourceId::Monitor(h) => Handler::start_free_threaded(Settings::new(
                    Monitor::from_raw_hmonitor(h as *mut std::ffi::c_void),
                    cursor,
                    border,
                    SecondaryWindowSettings::Default,
                    interval,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    flags,
                )),
                SourceId::Window(h) => {
                    let window = Window::from_raw_hwnd(h as *mut std::ffi::c_void);
                    if !window.is_valid() {
                        return Err("這個視窗已經關閉了".into());
                    }
                    Handler::start_free_threaded(Settings::new(
                        window,
                        cursor,
                        border,
                        SecondaryWindowSettings::Default,
                        interval,
                        DirtyRegionSettings::Default,
                        ColorFormat::Bgra8,
                        flags,
                    ))
                }
            };
            let control = result.map_err(|e| format!("無法開始擷取畫面：{e}"))?;
            Ok(Self {
                control: Some(control),
                closed,
            })
        }

        pub fn is_finished(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
                || self.control.as_ref().is_none_or(|c| c.is_finished())
        }

        pub fn stop(mut self) {
            if let Some(c) = self.control.take() {
                if let Err(e) = c.stop() {
                    tracing::warn!("stop capture: {e}");
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    //! 非 Windows：沒有擷取來源（方便在其他平台編譯檢查）。
    use std::sync::Arc;

    use cast_mirror::pipeline::VideoPipeline;

    use super::{SourceId, SourceInfo};

    pub fn list_sources() -> Vec<SourceInfo> {
        Vec::new()
    }

    pub fn source_size(_: SourceId) -> Option<(u32, u32)> {
        None
    }

    pub struct Capture;

    impl Capture {
        pub fn start(_: SourceId, _: Arc<VideoPipeline>, _: u32) -> Result<Self, String> {
            Err("只有 Windows 能擷取畫面".into())
        }

        pub fn is_finished(&self) -> bool {
            true
        }

        pub fn stop(self) {}
    }
}
