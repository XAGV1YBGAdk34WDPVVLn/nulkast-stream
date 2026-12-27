//! Pure-Rust animated "Vibing" standby screen renderer (BGRA8).
//!
//! Hardware-scaled by D3D11 VideoProcessor from 640x360 to the active output
//! preset (1080p/720p NV12) so Twitch stays live with a smooth animated screen
//! while waiting for a target game window to launch or restart.

pub const STANDBY_WIDTH: u32 = 640;
pub const STANDBY_HEIGHT: u32 = 360;

pub struct StandbyRenderer {
    width: u32,
    height: u32,
    target_name: String,
    buf: Vec<u8>,
    gx1: Vec<f32>,
    gx2: Vec<f32>,
    gy1: Vec<f32>,
    gy2: Vec<f32>,
}

impl StandbyRenderer {
    pub fn new(width: u32, height: u32, target_name: &str) -> Self {
        let sanitized: String = target_name
            .trim()
            .chars()
            .filter(|c| c.is_ascii())
            .map(|c| c.to_ascii_uppercase())
            .take(24)
            .collect();
        let display_name = if sanitized.is_empty() {
            "WINDOW".to_string()
        } else {
            sanitized
        };
        Self {
            width,
            height,
            target_name: display_name,
            buf: Vec::new(),
            gx1: Vec::new(),
            gx2: Vec::new(),
            gy1: Vec::new(),
            gy2: Vec::new(),
        }
    }

    /// Release ~1.5 MB of pixel and LUT buffers while a live game window is attached.
    #[allow(dead_code)]
    pub fn release_buffers(&mut self) {
        if !self.buf.is_empty() {
            self.buf = Vec::new();
            self.gx1 = Vec::new();
            self.gx2 = Vec::new();
            self.gy1 = Vec::new();
            self.gy2 = Vec::new();
        }
    }

    /// Render the animated "Vibing" frame at timestamp `t_secs` into BGRA8 bytes.
    pub fn render(&mut self, t_secs: f32) -> &[u8] {
        let w = self.width as usize;
        let h = self.height as usize;
        let needed = w * h * 4;
        if self.buf.len() != needed {
            self.buf.resize(needed, 0);
            self.gx1.resize(w, 0.0);
            self.gx2.resize(w, 0.0);
            self.gy1.resize(h, 0.0);
            self.gy2.resize(h, 0.0);
        }
        let inv_w = 1.0 / (w.max(1) as f32);
        let inv_h = 1.0 / (h.max(1) as f32);

        // Gently drifting aurora glow centers (normalized 0..1 coordinates)
        let cx1 = 0.28 + 0.16 * (t_secs * 0.45).sin();
        let cy1 = 0.36 + 0.12 * (t_secs * 0.33).cos();
        let cx2 = 0.72 + 0.14 * (t_secs * 0.39).cos();
        let cy2 = 0.62 + 0.14 * (t_secs * 0.51).sin();

        // Precompute separable 1D Gaussian lookup tables (2,000 exp() vs 460,800 per frame)
        for x in 0..w {
            let u = x as f32 * inv_w;
            let dx1 = (u - cx1) * 1.45;
            let dx2 = (u - cx2) * 1.45;
            self.gx1[x] = (-dx1 * dx1 * 4.5).exp() * 0.62;
            self.gx2[x] = (-dx2 * dx2 * 5.2).exp() * 0.42;
        }
        for y in 0..h {
            let v = y as f32 * inv_h;
            let dy1 = v - cy1;
            let dy2 = v - cy2;
            self.gy1[y] = (-dy1 * dy1 * 4.5).exp();
            self.gy2[y] = (-dy2 * dy2 * 5.2).exp();
        }

        // Background synthwave gradient + drifting Twitch-purple & teal aurora glow
        for y in 0..h {
            let v = y as f32 * inv_h;
            let base_r = 11.0 + (28.0 - 11.0) * v;
            let base_g = 8.0 + (16.0 - 8.0) * v;
            let base_b = 24.0 + (54.0 - 24.0) * v;
            let gy1 = self.gy1[y];
            let gy2 = self.gy2[y];

            // Subtle horizontal scanline feel
            let scan = if y % 3 == 0 { 0.94 } else { 1.0 };

            let row_offset = y * w * 4;
            for x in 0..w {
                let g1 = self.gx1[x] * gy1;
                let g2 = self.gx2[x] * gy2;

                let r = ((base_r + g1 * 145.0 + g2 * 40.0) * scan).clamp(0.0, 255.0) as u8;
                let g = ((base_g + g1 * 70.0 + g2 * 215.0) * scan).clamp(0.0, 255.0) as u8;
                let b = ((base_b + g1 * 255.0 + g2 * 200.0) * scan).clamp(0.0, 255.0) as u8;

                let idx = row_offset + x * 4;
                self.buf[idx] = b;
                self.buf[idx + 1] = g;
                self.buf[idx + 2] = r;
                self.buf[idx + 3] = 255;
            }
        }

        // Animated equalizer / spectrum bars across lower-middle third
        let num_bars = 15usize;
        let bar_w = (w as f32 * 0.022).max(4.0) as usize;
        let gap = (w as f32 * 0.012).max(2.0) as usize;
        let total_w = num_bars * bar_w + (num_bars - 1) * gap;
        let start_x = w.saturating_sub(total_w) / 2;
        let base_y = (h as f32 * 0.78) as usize;
        let max_bar_h = (h as f32 * 0.20) as usize;

        for i in 0..num_bars {
            let fi = i as f32;
            let s1 = (t_secs * 3.1 + fi * 0.55).sin() * 0.5 + 0.5;
            let s2 = (t_secs * 5.3 - fi * 0.85).sin() * 0.5 + 0.5;
            let s3 = (t_secs * 1.9 + fi * 1.15).cos() * 0.5 + 0.5;
            let amp = (0.18 + 0.82 * (0.45 * s1 + 0.35 * s2 + 0.20 * s3)).clamp(0.1, 1.0);
            let bar_h = (amp * max_bar_h as f32).max(4.0) as usize;
            let x0 = start_x + i * (bar_w + gap);
            let y0 = base_y.saturating_sub(bar_h);

            // Gradient from Twitch purple (#9146ff) to cyan (#28d7c8) across bars
            let frac = fi / (num_bars.saturating_sub(1).max(1) as f32);
            let cr = (145.0 * (1.0 - frac) + 40.0 * frac) as u8;
            let cg = (70.0 * (1.0 - frac) + 215.0 * frac) as u8;
            let cb = (255.0 * (1.0 - frac) + 200.0 * frac) as u8;

            for y in y0..base_y.min(h) {
                let vfade = 0.65 + 0.35 * ((base_y - y) as f32 / bar_h.max(1) as f32);
                let rr = (cr as f32 * vfade).clamp(0.0, 255.0) as u8;
                let gg = (cg as f32 * vfade).clamp(0.0, 255.0) as u8;
                let bb = (cb as f32 * vfade).clamp(0.0, 255.0) as u8;
                for x in x0..(x0 + bar_w).min(w) {
                    let idx = (y * w + x) * 4;
                    self.buf[idx] = bb;
                    self.buf[idx + 1] = gg;
                    self.buf[idx + 2] = rr;
                    self.buf[idx + 3] = 255;
                }
            }
        }

        // Animated dots cycling every ~0.6s
        let dot_count = ((t_secs / 0.6) as usize % 3) + 1;
        let dots = match dot_count {
            1 => ".",
            2 => "..",
            _ => "...",
        };
        let headline = format!("VIBING{dots}");
        let subtitle = format!("WAITING FOR {}", self.target_name);
        let footer = "NULKAST - STREAM STAYING LIVE";

        let headline_scale = (self.width / 80).max(2) as usize;
        let subtitle_scale = (self.width / 213).max(1) as usize;
        let footer_scale = (self.width / 320).max(1) as usize;

        let headline_y = (h as f32 * 0.25) as usize;
        let subtitle_y = (h as f32 * 0.45) as usize;
        let footer_y = (h as f32 * 0.85) as usize;

        self.draw_text_centered(&headline, headline_y, headline_scale, [255, 245, 242]);
        self.draw_text_centered(&subtitle, subtitle_y, subtitle_scale, [215, 232, 248]);
        self.draw_text_centered(footer, footer_y, footer_scale, [195, 165, 190]);

        &self.buf
    }

    fn draw_text_centered(&mut self, text: &str, top_y: usize, scale: usize, bgr: [u8; 3]) {
        if text.is_empty() || scale == 0 {
            return;
        }
        let char_w = 5 * scale;
        let spacing = scale;
        let count = text.chars().count();
        let total_w = count * char_w + count.saturating_sub(1) * spacing;
        let start_x = (self.width as usize).saturating_sub(total_w) / 2;

        // 1px-scaled drop shadow for crisp legibility over aurora glow
        let shadow_off = scale.max(1).min(3);
        let mut cx = start_x;
        for ch in text.chars() {
            let glyph = glyph_5x7(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5usize {
                    if (bits >> (4 - col)) & 1 == 1 {
                        let px = cx + col * scale;
                        let py = top_y + row * scale;
                        self.fill_rect(px + shadow_off, py + shadow_off, scale, scale, [18, 10, 14]);
                        self.fill_rect(px, py, scale, scale, bgr);
                    }
                }
            }
            cx += char_w + spacing;
        }
    }

    #[inline]
    fn fill_rect(&mut self, x0: usize, y0: usize, rw: usize, rh: usize, bgr: [u8; 3]) {
        let w = self.width as usize;
        let h = self.height as usize;
        let x1 = (x0 + rw).min(w);
        let y1 = (y0 + rh).min(h);
        for y in y0..y1 {
            let row = y * w * 4;
            for x in x0..x1 {
                let idx = row + x * 4;
                self.buf[idx] = bgr[0];
                self.buf[idx + 1] = bgr[1];
                self.buf[idx + 2] = bgr[2];
                self.buf[idx + 3] = 255;
            }
        }
    }
}

/// Compact 5x7 uppercase ASCII bitmap font (each byte stores bits 4..0 left-to-right).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        _ => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_bgra_frame_with_expected_size_and_alpha() {
        let mut renderer = StandbyRenderer::new(STANDBY_WIDTH, STANDBY_HEIGHT, "MyGame");
        let frame = renderer.render(0.5);
        assert_eq!(frame.len(), (STANDBY_WIDTH * STANDBY_HEIGHT * 4) as usize);

        let mut all_alpha_255 = true;
        let mut saw_non_black = false;
        let first_pixel = &frame[0..4];
        let mut saw_diff_pixel = false;
        for px in frame.chunks_exact(4) {
            if px[3] != 255 {
                all_alpha_255 = false;
                break;
            }
            if px[0] > 0 || px[1] > 0 || px[2] > 0 {
                saw_non_black = true;
            }
            if px != first_pixel {
                saw_diff_pixel = true;
            }
        }
        assert!(all_alpha_255);
        assert!(saw_non_black);
        assert!(saw_diff_pixel);
    }

    #[test]
    fn animation_changes_pixels_across_timestamps() {
        let mut renderer = StandbyRenderer::new(STANDBY_WIDTH, STANDBY_HEIGHT, "MyGame");
        let f1 = renderer.render(0.0).to_vec();
        let f2 = renderer.render(1.5).to_vec();
        assert_ne!(f1, f2);
    }

    #[test]
    fn handles_long_and_unicode_target_names_without_panic() {
        let mut renderer = StandbyRenderer::new(
            STANDBY_WIDTH,
            STANDBY_HEIGHT,
            "日本語ゲーム — Super Extremely Long Window Title That Exceeds 24 Chars",
        );
        let frame = renderer.render(2.0);
        assert_eq!(frame.len(), (STANDBY_WIDTH * STANDBY_HEIGHT * 4) as usize);
    }
}
