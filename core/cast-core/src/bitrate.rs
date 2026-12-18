//! 動態碼率（規格書 3.3）：網路或電視端跟不上時降低碼率，穩定一陣子再慢慢升回目標值。
//!
//! 只做決策，不碰編碼器。呼叫端大約每秒呼叫一次 [`BitrateController::tick`]，
//! 把這段時間的狀況（發送端佇列丟掉的封包、電視端回報丟掉的影格）帶進來，
//! 回傳 `Some(新碼率)` 時再交給編碼器。

use std::time::Duration;

/// 每次降碼率乘上的比例。
const DECREASE: f64 = 0.7;
/// 每次升碼率乘上的比例。
const INCREASE: f64 = 1.15;
/// 連續多久沒問題才開始升碼率。
const STABLE_FOR: Duration = Duration::from_secs(4);
/// 降碼率後至少隔多久才會再降，給編碼器反應時間。
const COOLDOWN: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone)]
pub struct BitrateController {
    target_bps: u32,
    min_bps: u32,
    current_bps: u32,
    stable: Duration,
    since_decrease: Duration,
}

impl BitrateController {
    /// `target_bps` 是使用者設定的碼率，`min_bps` 是最低不會再降的值。
    pub fn new(target_bps: u32, min_bps: u32) -> Self {
        let min_bps = min_bps.min(target_bps).max(1);
        Self {
            target_bps,
            min_bps,
            current_bps: target_bps,
            stable: Duration::ZERO,
            since_decrease: COOLDOWN,
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    pub fn target_bps(&self) -> u32 {
        self.target_bps
    }

    /// 使用者改了碼率：重新從新的目標值開始。
    pub fn set_target(&mut self, target_bps: u32) -> u32 {
        self.target_bps = target_bps.max(1);
        self.min_bps = self.min_bps.min(self.target_bps);
        self.current_bps = self.target_bps;
        self.stable = Duration::ZERO;
        self.current_bps
    }

    /// 經過 `elapsed`，期間有 `congested` 次壅塞訊號（丟封包或丟影格）。
    pub fn tick(&mut self, elapsed: Duration, congested: u64) -> Option<u32> {
        self.since_decrease += elapsed;
        if congested > 0 {
            self.stable = Duration::ZERO;
            if self.since_decrease < COOLDOWN || self.current_bps <= self.min_bps {
                return None;
            }
            self.since_decrease = Duration::ZERO;
            let next = ((f64::from(self.current_bps) * DECREASE) as u32).max(self.min_bps);
            return self.change(next);
        }
        self.stable += elapsed;
        if self.stable < STABLE_FOR || self.current_bps >= self.target_bps {
            return None;
        }
        self.stable = Duration::ZERO;
        let next = ((f64::from(self.current_bps) * INCREASE) as u32).min(self.target_bps);
        self.change(next)
    }

    fn change(&mut self, next: u32) -> Option<u32> {
        if next == self.current_bps {
            None
        } else {
            self.current_bps = next;
            Some(next)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn drops_on_congestion_and_recovers() {
        let mut c = BitrateController::new(10_000_000, 2_000_000);
        assert_eq!(c.tick(SEC, 0), None);
        assert_eq!(c.tick(SEC, 3), Some(7_000_000));
        // 冷卻時間內不會連續降。
        assert_eq!(c.tick(Duration::from_millis(500), 3), None);
        assert_eq!(c.tick(SEC, 1), Some(4_900_000));
        for _ in 0..10 {
            c.tick(SEC, 5);
        }
        assert_eq!(c.current_bps(), 2_000_000);
        // 穩定 4 秒後開始慢慢升，最多升回目標。
        let mut last = c.current_bps();
        for _ in 0..200 {
            if let Some(v) = c.tick(SEC, 0) {
                assert!(v > last);
                last = v;
            }
        }
        assert_eq!(c.current_bps(), 10_000_000);
    }

    #[test]
    fn set_target_resets() {
        let mut c = BitrateController::new(8_000_000, 1_000_000);
        c.tick(SEC, 1);
        assert!(c.current_bps() < 8_000_000);
        assert_eq!(c.set_target(12_000_000), 12_000_000);
        assert_eq!(c.tick(SEC, 0), None);
    }
}
