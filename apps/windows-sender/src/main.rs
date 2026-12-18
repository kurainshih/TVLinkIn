//! TVLinkIn Windows 發送端（規格書 4.2）。
//!
//! Phase 1：設備清單（含延遲）、選片/拖放推流、播放控制、Windows 系統匣駐留。
//! 鏡像（WGC / WASAPI / 硬體編碼）在 Phase 2 加入。GPUI 也支援 macOS / Linux，
//! 所以開發時可以在其他平台執行介面（沒有系統匣）。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod audio;
mod bridge;
mod capture;
mod crash;
mod hwenc;
mod opus_audio;
mod store;
#[cfg(windows)]
mod tray;

use gpui::{px, size, AppContext as _, Bounds, WindowBounds, WindowOptions};

fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "TVLinkIn 電腦".into())
}

fn main() {
    crash::init_logging();
    crash::install_panic_hook();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "TVLinkIn 啟動");

    let bridge = bridge::start(device_name());

    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let bounds = Bounds::centered(None, size(px(960.), px(640.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        let open = cx.open_window(options, move |window, cx| {
            #[cfg(windows)]
            tray::install(window, cx);
            let view = cx.new(|cx| app::SenderApp::new(bridge, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        });
        cx.spawn(async move |cx| {
            if let Err(e) = open.await {
                tracing::error!(error = ?e, "無法開啟視窗");
                crash::show_error(&format!(
                    "TVLinkIn 無法開啟視窗：\n{e:#}\n\n紀錄檔：{}",
                    crash::log_dir().join("tvlinkin.log").display()
                ));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}
