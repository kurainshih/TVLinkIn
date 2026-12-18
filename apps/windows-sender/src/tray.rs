//! Windows 系統匣駐留（規格書 4.2：搭配 tray-icon 縮小至系統匣背景駐留）。
//!
//! 按視窗的關閉鈕會把視窗藏起來，程式繼續在系統匣執行，維持與電視的連線；
//! 點系統匣圖示或選「顯示 TVLinkIn」叫回視窗，選「結束」才真的離開。

use gpui::{App, QuitMode, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
};

enum Action {
    Show,
    Quit,
}

/// 建立系統匣圖示並接管視窗的關閉鈕。失敗時保持一般視窗行為。
pub fn install(window: &mut Window, cx: &mut App) {
    let Some(hwnd) = hwnd_of(window) else {
        tracing::warn!("取不到視窗代碼，不啟用系統匣");
        return;
    };

    let show = MenuItem::new("顯示 TVLinkIn", true, None);
    let quit = MenuItem::new("結束", true, None);
    let menu = Menu::new();
    if let Err(e) = menu.append_items(&[&show, &quit]) {
        tracing::warn!(%e, "無法建立系統匣選單");
        return;
    }
    let tray = match TrayIconBuilder::new()
        .with_tooltip("TVLinkIn")
        .with_icon(icon())
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(%e, "無法建立系統匣圖示");
            return;
        }
    };

    let (tx, rx) = flume::unbounded();
    {
        let tx = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| match ev {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick { .. } => {
                let _ = tx.send(Action::Show);
            }
            _ => {}
        }));
    }
    let (show_id, quit_id) = (show.id().clone(), quit.id().clone());
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
        if ev.id == show_id {
            let _ = tx.send(Action::Show);
        } else if ev.id == quit_id {
            let _ = tx.send(Action::Quit);
        }
    })));

    // 關閉視窗只是藏起來，要從系統匣選「結束」才離開。
    cx.set_quit_mode(QuitMode::Explicit);
    window.on_window_should_close(cx, move |_, _| {
        set_visible(hwnd, false);
        false
    });

    cx.spawn(async move |cx| {
        // 圖示要一直留著，所以由這個任務持有。
        let _tray = tray;
        while let Ok(action) = rx.recv_async().await {
            match action {
                Action::Show => set_visible(hwnd, true),
                Action::Quit => {
                    cx.update(|cx| cx.quit());
                    break;
                }
            }
        }
    })
    .detach();
}

fn hwnd_of(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn set_visible(hwnd: isize, visible: bool) {
    let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
    // SAFETY: hwnd 來自 GPUI 建立的視窗，程式結束前都有效。
    unsafe {
        if visible {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// 32×32 的藍底白框小電視圖示，用程式畫出來，不必另外放圖檔。
fn icon() -> Icon {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let screen = (5..=26).contains(&x) && (7..=21).contains(&y);
            let border = screen && (x <= 6 || x >= 25 || y <= 8 || y >= 20);
            let stand = (14..=17).contains(&x) && (22..=24).contains(&y)
                || (10..=21).contains(&x) && y == 25;
            let px: [u8; 4] = if border || stand {
                [255, 255, 255, 255]
            } else {
                [37, 99, 235, 255]
            };
            rgba.extend_from_slice(&px);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid icon size")
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_builds() {
        let _ = super::icon();
    }
}
