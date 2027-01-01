#[cfg(any(windows, test))]
pub mod amf_ffi;
#[cfg(any(windows, test))]
pub mod nvenc_abi;
#[cfg(any(windows, test))]
pub mod nvenc_ffi;
#[cfg(windows)]
pub mod windows;

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;
pub const VENDOR_MICROSOFT: u32 = 0x1414;

/// Prevent Windows 11 from parking NulKast on EcoQoS E-cores or degrading
/// high-resolution waitable timer precision when minimized behind a fullscreen game.
pub fn disable_power_throttling() {
    #[cfg(windows)]
    {
        use ::windows::Win32::System::Threading::{
            GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        if ok.is_ok() {
            tracing::info!("Disabled Windows 11 EcoQoS / timer-resolution power throttling");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterCandidate {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_vram_bytes: u64,
    pub is_software: bool,
}

/// Rank DXGI hardware adapters across NVIDIA, AMD, and Intel topologies so discrete
/// GPUs (RTX 2000/3000/4000/5000, Radeon RX 6000/7000/9000, Intel Arc) are always chosen
/// over integrated GPUs, with optional `NULKAST_ADAPTER` override for testing.
#[allow(dead_code)]
pub fn select_preferred_adapter(
    candidates: &[AdapterCandidate],
    override_spec: Option<&str>,
) -> Option<u32> {
    let hw: Vec<&AdapterCandidate> = candidates
        .iter()
        .filter(|a| !a.is_software && a.vendor_id != VENDOR_MICROSOFT)
        .collect();
    if hw.is_empty() {
        return None;
    }

    if let Some(raw) = override_spec.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        if let Ok(idx) = lower.parse::<u32>() {
            if let Some(found) = hw.iter().find(|a| a.index == idx) {
                return Some(found.index);
            }
        }
        let target_vendor = match lower.as_str() {
            "nvidia" | "nv" => Some(VENDOR_NVIDIA),
            "amd" | "radeon" => Some(VENDOR_AMD),
            "intel" => Some(VENDOR_INTEL),
            _ => None,
        };
        if let Some(vid) = target_vendor {
            if let Some(found) = hw
                .iter()
                .filter(|a| a.vendor_id == vid)
                .max_by_key(|a| a.dedicated_vram_bytes)
            {
                return Some(found.index);
            }
        }
        if let Some(found) = hw
            .iter()
            .find(|a| a.name.to_ascii_lowercase().contains(&lower))
        {
            return Some(found.index);
        }
    }

    const TWO_GIB: u64 = 2 * 1024 * 1024 * 1024;
    let score = |a: &AdapterCandidate| -> (u8, u64, u8) {
        let is_discrete = match a.vendor_id {
            VENDOR_NVIDIA => true,
            VENDOR_AMD | VENDOR_INTEL => a.dedicated_vram_bytes >= TWO_GIB,
            _ => a.dedicated_vram_bytes >= TWO_GIB,
        };
        let tier = if is_discrete { 2 } else { 1 };
        let vendor_tiebreak = match a.vendor_id {
            VENDOR_NVIDIA => 3,
            VENDOR_AMD => 2,
            VENDOR_INTEL => 1,
            _ => 0,
        };
        (tier, a.dedicated_vram_bytes, vendor_tiebreak)
    };

    hw.into_iter().max_by_key(|a| score(a)).map(|a| a.index)
}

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

/// Compute a safe `GraphicsCaptureSession::SetMinUpdateInterval` duration (in 100ns ticks)
/// that avoids DWM VBlank skipping on 60/120/144/165/240/360 Hz monitors.
///
/// Setting `MinUpdateInterval` equal to `1/fps` (16.666ms at 60fps) sits right on the knife-edge
/// of 4x240Hz (16.667ms) and 1x60Hz (16.667ms), causing DWM to drop VBlanks down to 48 or 30fps.
/// Using 42% of the target frame interval (~7.0ms at 60fps, ~14.0ms at 30fps) keeps every common
/// refresh rate safely >= target FPS (e.g., exact 120Hz on 240/360Hz, 72Hz on 144Hz, 60Hz on 60Hz)
/// with >1.3ms jitter margin while still cutting 240/360Hz DWM copy bandwidth in half.
pub fn wgc_min_update_interval_100ns(fps: u32) -> i64 {
    let frame_100ns = 10_000_000i64 / (fps.max(1) as i64);
    ((frame_100ns * 42) / 100).max(10_000) // floor at 1 ms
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

    #[test]
    fn selects_discrete_gpu_across_nvidia_amd_and_intel_topologies() {
        let gib = 1024u64 * 1024 * 1024;
        let mib = 1024u64 * 1024;

        // 1. Intel iGPU + NVIDIA RTX 5080 + Basic Render
        let intel_nvidia = vec![
            AdapterCandidate {
                index: 0,
                name: "Intel(R) Graphics".into(),
                vendor_id: VENDOR_INTEL,
                dedicated_vram_bytes: 128 * mib,
                is_software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "NVIDIA GeForce RTX 5080 Laptop GPU".into(),
                vendor_id: VENDOR_NVIDIA,
                dedicated_vram_bytes: 16 * gib,
                is_software: false,
            },
            AdapterCandidate {
                index: 2,
                name: "Microsoft Basic Render Driver".into(),
                vendor_id: VENDOR_MICROSOFT,
                dedicated_vram_bytes: 0,
                is_software: true,
            },
        ];
        assert_eq!(select_preferred_adapter(&intel_nvidia, None), Some(1));
        assert_eq!(select_preferred_adapter(&intel_nvidia, Some("intel")), Some(0));

        // 2. Ryzen iGPU + NVIDIA RTX 3050 Laptop (4GB)
        let ryzen_3050 = vec![
            AdapterCandidate {
                index: 0,
                name: "AMD Radeon(TM) 680M Graphics".into(),
                vendor_id: VENDOR_AMD,
                dedicated_vram_bytes: 512 * mib,
                is_software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "NVIDIA GeForce RTX 3050 Laptop GPU".into(),
                vendor_id: VENDOR_NVIDIA,
                dedicated_vram_bytes: 4 * gib,
                is_software: false,
            },
        ];
        assert_eq!(select_preferred_adapter(&ryzen_3050, None), Some(1));

        // 3. AMD Advantage Laptop (Ryzen iGPU + Radeon RX 6700M 10GB)
        let amd_advantage = vec![
            AdapterCandidate {
                index: 0,
                name: "AMD Radeon(TM) 680M Graphics".into(),
                vendor_id: VENDOR_AMD,
                dedicated_vram_bytes: 512 * mib,
                is_software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "AMD Radeon RX 6700M".into(),
                vendor_id: VENDOR_AMD,
                dedicated_vram_bytes: 10 * gib,
                is_software: false,
            },
        ];
        assert_eq!(select_preferred_adapter(&amd_advantage, None), Some(1));

        // 4. Intel CPU + AMD Radeon RX 6700 XT Desktop
        let intel_amd = vec![
            AdapterCandidate {
                index: 0,
                name: "Intel(R) UHD Graphics 770".into(),
                vendor_id: VENDOR_INTEL,
                dedicated_vram_bytes: 128 * mib,
                is_software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "AMD Radeon RX 6700 XT".into(),
                vendor_id: VENDOR_AMD,
                dedicated_vram_bytes: 12 * gib,
                is_software: false,
            },
        ];
        assert_eq!(select_preferred_adapter(&intel_amd, None), Some(1));

        // 5. Intel CPU + Intel Arc A770
        let intel_arc = vec![
            AdapterCandidate {
                index: 0,
                name: "Intel(R) UHD Graphics 770".into(),
                vendor_id: VENDOR_INTEL,
                dedicated_vram_bytes: 128 * mib,
                is_software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "Intel(R) Arc(TM) A770 Graphics".into(),
                vendor_id: VENDOR_INTEL,
                dedicated_vram_bytes: 16 * gib,
                is_software: false,
            },
        ];
        assert_eq!(select_preferred_adapter(&intel_arc, None), Some(1));
    }

    #[test]
    fn wgc_min_update_interval_never_starves_common_refresh_rates() {
        for target_fps in [30u32, 60u32] {
            let min_int_ms = wgc_min_update_interval_100ns(target_fps) as f64 / 10_000.0;
            for refresh_hz in [60.0f64, 75.0, 100.0, 120.0, 144.0, 165.0, 240.0, 360.0] {
                let vblank_ms = 1000.0 / refresh_hz;
                // Account for +/-0.5ms DWM timestamp jitter on the worst-case (early) side
                let mut skips = 1u32;
                while (skips as f64 * vblank_ms) - 0.5 < min_int_ms {
                    skips += 1;
                }
                let effective_fps = refresh_hz / skips as f64;
                assert!(
                    effective_fps >= target_fps as f64,
                    "refresh={refresh_hz}Hz starved target={target_fps}fps: min_int={min_int_ms:.2}ms -> skips={skips} -> {effective_fps:.1}fps"
                );
            }
        }
    }
}
