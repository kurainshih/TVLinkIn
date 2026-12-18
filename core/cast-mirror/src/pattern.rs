//! 測試畫面：漸層底色加上一條移動的白色直條與一個跳動的方塊。

/// 產生 BGRA 測試畫面。
pub struct TestPattern {
    width: u32,
    height: u32,
    frame: u64,
    buf: Vec<u8>,
}

impl TestPattern {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame: 0,
            buf: vec![0; (width * height * 4) as usize],
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 下一幀（每列 `width * 4` 位元組，沒有補齊）。
    pub fn next_frame(&mut self) -> &[u8] {
        let (w, h) = (self.width as usize, self.height as usize);
        let bar = (self.frame as usize * 4) % w.max(1);
        let bar_w = (w / 40).max(2);
        let box_size = (h / 6).max(4);
        let box_x = (self.frame as usize * 3) % w.saturating_sub(box_size).max(1);
        let box_y = (self.frame as usize * 2) % h.saturating_sub(box_size).max(1);
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let mut px = [
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    96,
                    255,
                ];
                if x >= bar && x < bar + bar_w {
                    px = [255, 255, 255, 255];
                }
                if (box_x..box_x + box_size).contains(&x) && (box_y..box_y + box_size).contains(&y)
                {
                    px = [0, 64, 255, 255];
                }
                self.buf[i..i + 4].copy_from_slice(&px);
            }
        }
        self.frame += 1;
        &self.buf
    }
}
