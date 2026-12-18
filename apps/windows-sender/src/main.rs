//! TVLinkIn Windows 發送端（規格書 4.2）。
//!
//! Phase 1：設備清單、選片/拖放推流、播放控制。鏡像（WGC / WASAPI /
//! 硬體編碼）與系統匣駐留在 Phase 2 之後加入。GPUI 也支援 macOS / Linux，
//! 所以開發時可以在其他平台執行介面。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod bridge;

use gpui::{px, size, AppContext as _, Bounds, TaskExt as _, WindowBounds, WindowOptions};

fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "TVLinkIn 電腦".into())
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let bridge = bridge::start(device_name());

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let bounds = Bounds::centered(None, size(px(960.), px(640.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| app::SenderApp::new(bridge, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
