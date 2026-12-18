//! 啟動錯誤與閃退紀錄。
//!
//! 正式版在 Windows 上沒有主控台，panic 訊息會直接消失。這裡把紀錄寫到
//! `%LOCALAPPDATA%\TVLinkIn\`（其他平台用暫存資料夾），閃退時再跳出對話框告訴使用者原因。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// 紀錄檔所在資料夾。
pub fn log_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("TVLinkIn")
}

/// 開啟（覆寫）這次執行的紀錄檔。
pub fn open_log() -> Option<(PathBuf, File)> {
    let dir = log_dir();
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join("tvlinkin.log");
    let file = File::create(&path).ok()?;
    Some((path, file))
}

/// 設定 tracing：同時寫到標準輸出與紀錄檔。
pub fn init_logging() {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,tvlinkin=debug".into());
    match open_log() {
        Some((_, file)) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::io::stdout.and(Mutex::new(file)))
            .init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
}

/// 安裝 panic hook：把錯誤與 backtrace 存到 crash.log，並跳出對話框。
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let thread = std::thread::current();
        let report = format!(
            "TVLinkIn {} 發生錯誤\n執行緒：{}\n{info}\n\n{backtrace}\n",
            env!("CARGO_PKG_VERSION"),
            thread.name().unwrap_or("?"),
        );
        tracing::error!("{report}");
        let path = log_dir().join("crash.log");
        let saved = fs::create_dir_all(log_dir()).is_ok()
            && OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .and_then(|mut f| f.write_all(report.as_bytes()))
                .is_ok();
        let summary = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "未知錯誤".into());
        let where_saved = if saved {
            format!("\n\n詳細紀錄已存到：\n{}", path.display())
        } else {
            String::new()
        };
        // 背景執行緒的錯誤只記錄，主執行緒的錯誤才會讓程式結束，這時才跳視窗。
        if thread.name() == Some("main") {
            show_error(&format!("TVLinkIn 無法繼續執行：\n{summary}{where_saved}"));
        }
        default_hook(info);
    }));
}

/// 顯示錯誤對話框（Windows），其他平台只印到標準錯誤。
pub fn show_error(message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let text = wide(message);
        let title = wide("TVLinkIn");
        // SAFETY: 兩個字串都以 0 結尾，並在呼叫期間存活。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("{message}");
}
