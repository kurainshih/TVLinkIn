//! Windows 正式版的連結設定。
//!
//! GPUI 的版面計算會用到很深的遞迴，Windows 主執行緒預設只有 1 MB 堆疊，
//! 容易在開視窗時堆疊溢位，程式會直接消失、連 panic 訊息都沒有。
//! Zed 也是把主執行緒堆疊加大到 8 MB，這裡照做。

fn main() {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "msvc" {
        println!("cargo:rustc-link-arg-bins=/STACK:{}", 8 * 1024 * 1024);
    }
    println!("cargo:rerun-if-changed=build.rs");
}
