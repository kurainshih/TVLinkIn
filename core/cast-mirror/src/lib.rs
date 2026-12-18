//! 即時鏡像的影音處理（規格書 3.3 模式 A、Phase 2）。
//!
//! 與作業系統無關的部分都放這裡，Windows 發送端只負責擷取畫面與聲音：
//!
//! - [`scale`]：BGRA 畫面縮放並轉成 I420（等比縮放、上下或左右補黑邊）。
//! - [`video`]：H.264 編碼，把 SPS/PPS 拆成獨立的「編碼設定」封包。
//! - [`pipeline`]：編碼執行緒，只處理最新一幀、依 FPS 限速、收到要求就補關鍵幀。
//! - [`bitrate`]：依丟包情況動態調整碼率。
//! - [`audio`]：把擷取到的浮點樣本轉成 16-bit PCM，切成 10 ms 一包。
//! - [`pattern`]：測試畫面，給命令列工具與測試用。
//!
//! 編碼目前用 OpenH264（軟體編碼）。規格書要求的硬體編碼（Media Foundation /
//! NVENC / QSV / AMF）之後以另一個 [`video::Encoder`] 實作加入。

pub mod annexb;
pub mod audio;
pub use cast_core::bitrate;
pub mod pattern;
pub mod pipeline;
pub mod scale;
pub mod video;

use std::time::Instant;

use cast_core::media::MediaPacket;
use cast_core::mirror::{MediaSink, SendOutcome};

/// 影音共用的時間基準，PTS 以微秒計。
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    start: Instant,
}

impl Clock {
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    pub fn now_us(&self) -> u64 {
        self.at_us(Instant::now())
    }

    pub fn at_us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.start).as_micros() as u64
    }
}

/// 封包的去處。正式用 [`MediaSink`]，測試可以換成記憶體。
pub trait PacketSink: Send + Sync + 'static {
    fn send(&self, packet: MediaPacket) -> SendOutcome;
    /// 下游丟過影像封包或對方要求補關鍵幀；讀取後清除。
    fn take_keyframe_request(&self) -> bool;
}

impl PacketSink for MediaSink {
    fn send(&self, packet: MediaPacket) -> SendOutcome {
        MediaSink::send(self, packet)
    }

    fn take_keyframe_request(&self) -> bool {
        MediaSink::take_keyframe_request(self)
    }
}
