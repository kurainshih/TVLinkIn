//! TVLinkIn 的線路格式定義（規格書第 3.1 與第 5 節）。
//!
//! - [`discovery`]：mDNS 服務類型與 TXT Record 欄位。
//! - [`control`]：控制通道訊息（JSON，4 bytes 長度前綴）。
//! - [`media`]：媒體通道 16 bytes 封包標頭。
//!
//! 這個 crate 不依賴任何非同步執行期，Android 與 Windows 端都能直接使用。

pub mod control;
pub mod discovery;
pub mod media;

/// 目前的協定版本，放在 mDNS TXT `ver` 與 HELLO 訊息中。
pub const PROTOCOL_VERSION: u32 = 1;
