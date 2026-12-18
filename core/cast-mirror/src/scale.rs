//! BGRA → I420 縮放轉換。
//!
//! 等比縮放到輸出尺寸，多出來的部分補黑邊。縮放用雙線性內插（定點數），
//! 色彩轉換用 BT.709 有限範圍（與編碼器 VUI 宣告一致）。

/// 在 `max_w` × `max_h` 內等比縮放 `src_w` × `src_h`，回傳偶數寬高；不放大。
pub fn fit_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (src_w, src_h) = (src_w.max(2), src_h.max(2));
    let scale = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(src_w as f64 * scale), even(src_h as f64 * scale))
}

/// 一個方向的取樣表：每個輸出座標對應的兩個來源座標與權重（0..=256）。
#[derive(Debug, Clone)]
struct Axis {
    lo: Vec<u32>,
    hi: Vec<u32>,
    w: Vec<u32>,
}

impl Axis {
    fn new(src: u32, dst: u32) -> Self {
        let mut lo = Vec::with_capacity(dst as usize);
        let mut hi = Vec::with_capacity(dst as usize);
        let mut w = Vec::with_capacity(dst as usize);
        let ratio = src as f64 / dst as f64;
        for i in 0..dst {
            let pos = ((i as f64 + 0.5) * ratio - 0.5).clamp(0.0, (src - 1) as f64);
            let l = pos.floor() as u32;
            let h = (l + 1).min(src - 1);
            lo.push(l);
            hi.push(h);
            w.push(((pos - l as f64) * 256.0).round() as u32);
        }
        Self { lo, hi, w }
    }
}

/// 固定來源與輸出尺寸的轉換器。來源尺寸改變時重建即可。
#[derive(Debug, Clone)]
pub struct BgraToI420 {
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    /// 畫面在輸出中的位置（偶數）。
    off_x: u32,
    off_y: u32,
    pic_w: u32,
    pic_h: u32,
    x: Axis,
    y: Axis,
    /// 兩列 RGB 暫存，算 2×2 色度平均用。
    rows: [Vec<[u16; 3]>; 2],
}

impl BgraToI420 {
    pub fn new(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Self {
        assert!(out_w >= 2 && out_h >= 2 && out_w.is_multiple_of(2) && out_h.is_multiple_of(2));
        let (src_w, src_h) = (src_w.max(1), src_h.max(1));
        let (pic_w, pic_h) = {
            let scale = (out_w as f64 / src_w as f64).min(out_h as f64 / src_h as f64);
            let even = |v: f64| ((v.round() as u32) & !1).max(2);
            (
                even(src_w as f64 * scale).min(out_w),
                even(src_h as f64 * scale).min(out_h),
            )
        };
        let off_x = ((out_w - pic_w) / 2) & !1;
        let off_y = ((out_h - pic_h) / 2) & !1;
        Self {
            src_w,
            src_h,
            out_w,
            out_h,
            off_x,
            off_y,
            pic_w,
            pic_h,
            x: Axis::new(src_w, pic_w),
            y: Axis::new(src_h, pic_h),
            rows: [vec![[0; 3]; out_w as usize], vec![[0; 3]; out_w as usize]],
        }
    }

    pub fn source_size(&self) -> (u32, u32) {
        (self.src_w, self.src_h)
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.out_w, self.out_h)
    }

    /// I420 緩衝區大小。
    pub fn i420_len(&self) -> usize {
        let (w, h) = (self.out_w as usize, self.out_h as usize);
        w * h + 2 * (w / 2) * (h / 2)
    }

    /// 轉換一幀。`bgra` 每列 `stride` 位元組；`out` 會被調整成 [`Self::i420_len`]。
    ///
    /// # Panics
    ///
    /// `bgra` 小於 `stride * (src_h - 1) + src_w * 4` 時會 panic。
    pub fn convert(&mut self, bgra: &[u8], stride: usize, out: &mut Vec<u8>) {
        let (w, h) = (self.out_w as usize, self.out_h as usize);
        assert!(stride >= self.src_w as usize * 4);
        assert!(bgra.len() >= stride * (self.src_h as usize - 1) + self.src_w as usize * 4);
        out.resize(self.i420_len(), 0);
        let (y_plane, uv) = out.split_at_mut(w * h);
        let (u_plane, v_plane) = uv.split_at_mut((w / 2) * (h / 2));

        for pair in 0..h / 2 {
            for k in 0..2 {
                let row = pair * 2 + k;
                self.fill_row(bgra, stride, row);
                let rgb = &self.rows[k];
                let y_row = &mut y_plane[row * w..(row + 1) * w];
                for (dst, px) in y_row.iter_mut().zip(rgb.iter()) {
                    *dst = luma(*px);
                }
            }
            let (r0, r1) = (&self.rows[0], &self.rows[1]);
            let u_row = &mut u_plane[pair * (w / 2)..(pair + 1) * (w / 2)];
            let v_row = &mut v_plane[pair * (w / 2)..(pair + 1) * (w / 2)];
            for cx in 0..w / 2 {
                let mut sum = [0u32; 3];
                for px in [r0[2 * cx], r0[2 * cx + 1], r1[2 * cx], r1[2 * cx + 1]] {
                    for c in 0..3 {
                        sum[c] += u32::from(px[c]);
                    }
                }
                let avg = [
                    (sum[0] / 4) as u16,
                    (sum[1] / 4) as u16,
                    (sum[2] / 4) as u16,
                ];
                let (u, v) = chroma(avg);
                u_row[cx] = u;
                v_row[cx] = v;
            }
        }
    }

    /// 算出輸出第 `row` 列的 RGB（黑邊為 0）。
    fn fill_row(&mut self, bgra: &[u8], stride: usize, row: usize) {
        let k = row % 2;
        let buf = &mut self.rows[k];
        let row = row as u32;
        if row < self.off_y || row >= self.off_y + self.pic_h {
            buf.fill([0; 3]);
            return;
        }
        let py = (row - self.off_y) as usize;
        let (y0, y1, wy) = (self.y.lo[py] as usize, self.y.hi[py] as usize, self.y.w[py]);
        let line0 = &bgra[y0 * stride..];
        let line1 = &bgra[y1 * stride..];
        let (off_x, pic_w) = (self.off_x as usize, self.pic_w as usize);
        buf[..off_x].fill([0; 3]);
        buf[off_x + pic_w..].fill([0; 3]);
        for (px, out) in buf[off_x..off_x + pic_w].iter_mut().enumerate() {
            let (x0, x1, wx) = (
                self.x.lo[px] as usize * 4,
                self.x.hi[px] as usize * 4,
                self.x.w[px],
            );
            // BGRA → [R, G, B]
            for (c, src_c) in [(0usize, 2usize), (1, 1), (2, 0)] {
                let a = u32::from(line0[x0 + src_c]);
                let b = u32::from(line0[x1 + src_c]);
                let c0 = u32::from(line1[x0 + src_c]);
                let d = u32::from(line1[x1 + src_c]);
                let top = a * (256 - wx) + b * wx;
                let bottom = c0 * (256 - wx) + d * wx;
                out[c] = ((top * (256 - wy) + bottom * wy + 32_768) >> 16) as u16;
            }
        }
    }
}

/// BT.709 有限範圍（16..235）的亮度。係數放大 2^16。
#[inline]
fn luma([r, g, b]: [u16; 3]) -> u8 {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let y = (11_966 * r + 40_254 * g + 4_064 * b + 32_768) >> 16;
    (y + 16).clamp(0, 255) as u8
}

/// BT.709 有限範圍（16..240）的色度。
#[inline]
fn chroma([r, g, b]: [u16; 3]) -> (u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let u = (-6_596 * r - 22_189 * g + 28_784 * b + 32_768) >> 16;
    let v = (28_784 * r - 26_145 * g - 2_639 * b + 32_768) >> 16;
    ((u + 128).clamp(0, 255) as u8, (v + 128).clamp(0, 255) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter()
            .copied()
            .cycle()
            .take((w * h * 4) as usize)
            .collect()
    }

    #[test]
    fn fit_keeps_aspect_and_even() {
        assert_eq!(fit_size(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(fit_size(2560, 1440, 1280, 720), (1280, 720));
        assert_eq!(fit_size(1280, 720, 1920, 1080), (1280, 720));
        // 直式視窗
        let (w, h) = fit_size(801, 1201, 1920, 1080);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert!(h <= 1080 && w < h);
    }

    #[test]
    fn colors_convert_to_bt709_limited() {
        let mut out = Vec::new();
        let mut white = BgraToI420::new(4, 4, 4, 4);
        white.convert(&solid(4, 4, [255, 255, 255, 255]), 16, &mut out);
        assert_eq!(out[0], 235);
        assert_eq!(out[16], 128);
        assert_eq!(out[20], 128);

        let mut black = BgraToI420::new(4, 4, 4, 4);
        black.convert(&solid(4, 4, [0, 0, 0, 255]), 16, &mut out);
        assert_eq!(out[0], 16);

        // 純紅：BT.709 Y≈63、U≈102、V≈240
        let mut red = BgraToI420::new(4, 4, 4, 4);
        red.convert(&solid(4, 4, [0, 0, 255, 255]), 16, &mut out);
        assert!((62..=64).contains(&out[0]), "Y={}", out[0]);
        assert!((100..=104).contains(&out[16]), "U={}", out[16]);
        assert!((238..=241).contains(&out[20]), "V={}", out[20]);
    }

    #[test]
    fn letterbox_fills_black_bars() {
        // 4:3 來源放進 16:9 輸出：左右黑邊。
        let mut conv = BgraToI420::new(40, 30, 64, 36);
        let mut out = Vec::new();
        conv.convert(&solid(40, 30, [255, 255, 255, 255]), 160, &mut out);
        assert_eq!(out.len(), 64 * 36 * 3 / 2);
        let row = &out[18 * 64..19 * 64];
        assert_eq!(row[0], 16, "左邊黑邊");
        assert_eq!(row[63], 16, "右邊黑邊");
        assert_eq!(row[32], 235, "中間是畫面");
    }

    #[test]
    fn handles_padded_stride_and_downscale() {
        let (w, h, stride) = (100u32, 50u32, 512usize);
        let mut bgra = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                bgra[y * stride + x * 4..y * stride + x * 4 + 4]
                    .copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mut conv = BgraToI420::new(w, h, 50, 26);
        let mut out = Vec::new();
        conv.convert(&bgra, stride, &mut out);
        assert!(out[..50 * 24].contains(&235));
    }
}
