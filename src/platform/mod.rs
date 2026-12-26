#[cfg(windows)]
pub mod windows;

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    Window { hwnd: isize, pid: u32 },
    Monitor { hmonitor: isize },
    WaitForWindow { title_pattern: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    pub label: String,
    pub target: CaptureTarget,
}

#[cfg(windows)]
pub use self::windows::sources::enumerate_sources;

#[cfg(not(windows))]
pub fn enumerate_sources() -> Vec<CaptureSource> {
    vec![CaptureSource {
        label: "[Demo] Simulated Game Window (non-Windows build)".to_string(),
        target: CaptureTarget::Window { hwnd: 0, pid: 0 },
    }]
}

/// Compute a centered `(left, top, right, bottom)` destination rectangle inside
/// `(out_w, out_h)` that preserves the source aspect ratio (letterbox or pillarbox).
/// All coordinates are snapped to even pixels for NV12 4:2:0 chroma alignment.
pub fn compute_letterbox_rect(
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
) -> (i32, i32, i32, i32) {
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return (0, 0, out_w as i32, out_h as i32);
    }

    let out_w_even = (out_w & !1).max(2);
    let out_h_even = (out_h & !1).max(2);

    let src_ratio = src_w as f64 / src_h as f64;
    let out_ratio = out_w as f64 / out_h as f64;

    let (mut dst_w, mut dst_h) = if (src_ratio - out_ratio).abs() < 1e-3 {
        (out_w_even, out_h_even)
    } else if src_ratio > out_ratio {
        // Wider than output (e.g. 21:9 -> 16:9): letterbox top/bottom
        let w = out_w_even;
        let h = ((out_w as f64 / src_ratio).round() as u32).clamp(2, out_h_even);
        (w, h)
    } else {
        // Taller than output (e.g. 4:3 / 16:10 -> 16:9): pillarbox left/right
        let h = out_h_even;
        let w = ((out_h as f64 * src_ratio).round() as u32).clamp(2, out_w_even);
        (w, h)
    };

    // Snap dimensions to even numbers for NV12 4:2:0 chroma alignment
    dst_w = (dst_w & !1).max(2).min(out_w_even);
    dst_h = (dst_h & !1).max(2).min(out_h_even);

    // Center and snap offsets to even numbers
    let left = (((out_w - dst_w) / 2) & !1) as i32;
    let top = (((out_h - dst_h) / 2) & !1) as i32;
    let right = (left + dst_w as i32).min(out_w as i32);
    let bottom = (top + dst_h as i32).min(out_h as i32);

    (left, top, right, bottom)
}

/// Truncate long window titles (e.g. browser tabs) to at most `max_chars`
/// Unicode scalar values so dropdowns stay compact and readable.
pub fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let prefix: String = s.chars().take(max_chars - 3).collect();
    format!("{}...", prefix.trim_end())
}

/// Strip the trailing `" (PID ...)"` suffix from a capture source label
/// so restarted windows with new HWNDs/PIDs match seamlessly.
pub fn window_title_key(label: &str) -> &str {
    label
        .rsplit_once(" (PID ")
        .map(|(title, _)| title.trim())
        .unwrap_or_else(|| label.trim())
}

/// Find the first capture source whose title key matches `title_key` (case-insensitive).
/// Checks exact title-key match first, then falls back to substring match on window sources.
pub fn find_source_by_title_key<'a>(
    sources: &'a [CaptureSource],
    title_key: &str,
) -> Option<&'a CaptureSource> {
    let needle = title_key.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    sources
        .iter()
        .find(|s| {
            matches!(s.target, CaptureTarget::Window { .. })
                && window_title_key(&s.label).to_ascii_lowercase() == needle
        })
        .or_else(|| {
            sources.iter().find(|s| {
                matches!(s.target, CaptureTarget::Window { .. })
                    && window_title_key(&s.label)
                        .to_ascii_lowercase()
                        .contains(&needle)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_even(rect: (i32, i32, i32, i32)) {
        let (l, t, r, b) = rect;
        assert_eq!(l % 2, 0, "left not even: {rect:?}");
        assert_eq!(t % 2, 0, "top not even: {rect:?}");
        assert_eq!(r % 2, 0, "right not even: {rect:?}");
        assert_eq!(b % 2, 0, "bottom not even: {rect:?}");
        assert!(l >= 0 && t >= 0 && r > l && b > t, "invalid rect: {rect:?}");
    }

    #[test]
    fn letterbox_16_9_fills_frame() {
        let rect = compute_letterbox_rect(1920, 1080, 1920, 1080);
        assert_eq!(rect, (0, 0, 1920, 1080));
        assert_even(rect);
    }

    #[test]
    fn letterbox_21_9_bars_top_and_bottom() {
        let rect = compute_letterbox_rect(3440, 1440, 1920, 1080);
        assert_even(rect);
        let (l, t, r, b) = rect;
        assert_eq!(l, 0);
        assert_eq!(r, 1920);
        assert!(t > 0 && b < 1080);
        let dst_ratio = (r - l) as f64 / (b - t) as f64;
        let src_ratio = 3440.0 / 1440.0;
        assert!((dst_ratio - src_ratio).abs() < 0.02);
    }

    #[test]
    fn pillarbox_4_3_bars_left_and_right() {
        let rect = compute_letterbox_rect(1024, 768, 1920, 1080);
        assert_even(rect);
        let (l, t, r, b) = rect;
        assert_eq!(t, 0);
        assert_eq!(b, 1080);
        assert!(l > 0 && r < 1920);
        let dst_ratio = (r - l) as f64 / (b - t) as f64;
        let src_ratio = 1024.0 / 768.0;
        assert!((dst_ratio - src_ratio).abs() < 0.02);
    }

    #[test]
    fn pillarbox_16_10_bars_left_and_right() {
        let rect = compute_letterbox_rect(2560, 1600, 1920, 1080);
        assert_even(rect);
        let (l, t, r, b) = rect;
        assert_eq!(t, 0);
        assert_eq!(b, 1080);
        assert!(l > 0 && r < 1920);
        let dst_ratio = (r - l) as f64 / (b - t) as f64;
        let src_ratio = 2560.0 / 1600.0;
        assert!((dst_ratio - src_ratio).abs() < 0.02);
    }

    #[test]
    fn truncates_long_and_unicode_labels() {
        assert_eq!(truncate_label("Short Window", 56), "Short Window");
        let long = "Game Engine Editor - Very Long Scene Path and Project Build Configuration Window Title";
        let out = truncate_label(long, 56);
        assert!(out.ends_with("..."));
        assert!(out.chars().count() <= 56);

        let unicode = "日本語のゲームタイトル — とても長いウィンドウ名テスト";
        let uout = truncate_label(unicode, 12);
        assert!(uout.ends_with("..."));
        assert!(uout.chars().count() <= 12);
    }

    #[test]
    fn matches_restarted_window_by_title_key() {
        let sources = vec![
            CaptureSource {
                label: "Microsoft Edge (PID 111)".to_string(),
                target: CaptureTarget::Window { hwnd: 1, pid: 111 },
            },
            CaptureSource {
                label: "MyGame (PID 99999)".to_string(),
                target: CaptureTarget::Window { hwnd: 2, pid: 99999 },
            },
        ];
        assert_eq!(window_title_key("MyGame (PID 18572)"), "MyGame");
        let matched = find_source_by_title_key(&sources, window_title_key("MyGame (PID 18572)"))
            .expect("must match restarted MyGame");
        assert_eq!(matched.target, CaptureTarget::Window { hwnd: 2, pid: 99999 });
        assert!(find_source_by_title_key(&sources, "Missing Game").is_none());
    }

    #[test]
    fn matches_window_by_substring_and_skips_monitors() {
        let sources = vec![
            CaptureSource {
                label: "[Display] MyGame Monitor 1".to_string(),
                target: CaptureTarget::Monitor { hmonitor: 99 },
            },
            CaptureSource {
                label: "MyGame - Dev Build (PID 42)".to_string(),
                target: CaptureTarget::Window { hwnd: 7, pid: 42 },
            },
        ];
        let matched = find_source_by_title_key(&sources, "MyGame")
            .expect("must match MyGame window via substring");
        assert_eq!(matched.target, CaptureTarget::Window { hwnd: 7, pid: 42 });
    }
}
