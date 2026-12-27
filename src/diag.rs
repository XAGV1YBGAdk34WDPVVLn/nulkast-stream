//! Self-contained process footprint sampler and secret-safe diagnostic report builder.

use crate::config::AppConfig;
use crate::stats::StreamStats;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessSnapshot {
    pub cpu_sys_pct: f64,
    pub cpu_cores: f64,
    pub working_set_mb: f64,
    pub private_mb: f64,
    pub handles: u32,
}

pub struct ProcessSampler {
    #[cfg(windows)]
    last_wall: std::time::Instant,
    #[cfg(windows)]
    last_proc_100ns: u64,
    #[cfg(windows)]
    logical_cores: f64,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSampler {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            let logical_cores = std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0);
            Self {
                last_wall: std::time::Instant::now(),
                last_proc_100ns: query_process_time_100ns(),
                logical_cores,
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    pub fn sample(&mut self) -> ProcessSnapshot {
        #[cfg(windows)]
        {
            use windows::Win32::System::ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
            };
            use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

            let proc_handle = unsafe { GetCurrentProcess() };

            let now = std::time::Instant::now();
            let cur_proc_100ns = query_process_time_100ns();
            let dt_100ns = now.duration_since(self.last_wall).as_nanos() as f64 / 100.0;
            let d_proc = cur_proc_100ns.saturating_sub(self.last_proc_100ns) as f64;
            self.last_wall = now;
            self.last_proc_100ns = cur_proc_100ns;

            let cpu_cores = if dt_100ns > 0.0 {
                d_proc / dt_100ns
            } else {
                0.0
            };
            let cpu_sys_pct = (cpu_cores / self.logical_cores) * 100.0;

            let mut pmc = PROCESS_MEMORY_COUNTERS::default();
            let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let (working_set_mb, private_mb) =
                if unsafe { K32GetProcessMemoryInfo(proc_handle, &mut pmc, cb) }.as_bool() {
                    (
                        pmc.WorkingSetSize as f64 / (1024.0 * 1024.0),
                        pmc.PagefileUsage as f64 / (1024.0 * 1024.0),
                    )
                } else {
                    (0.0, 0.0)
                };

            let mut handles: u32 = 0;
            let _ = unsafe { GetProcessHandleCount(proc_handle, &mut handles) };

            ProcessSnapshot {
                cpu_sys_pct,
                cpu_cores,
                working_set_mb,
                private_mb,
                handles,
            }
        }
        #[cfg(not(windows))]
        {
            ProcessSnapshot::default()
        }
    }
}

#[cfg(windows)]
fn query_process_time_100ns() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_ok() {
        let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
        let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
        k.saturating_add(u)
    } else {
        0
    }
}

/// Read up to the last `max_lines` lines from `nulkast.log` without loading the whole file.
pub fn read_log_tail(max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let path = AppConfig::log_path();
    let Ok(mut file) = std::fs::File::open(&path) else {
        return String::new();
    };
    const MAX_READ_BYTES: u64 = 64 * 1024;
    if let Ok(meta) = file.metadata() {
        if meta.len() > MAX_READ_BYTES {
            let _ = file.seek(SeekFrom::Start(meta.len() - MAX_READ_BYTES));
        }
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Format a clipboard-ready diagnostic summary. Strictly redacts stream keys and OAuth tokens.
pub fn format_diag_report(
    cfg: &AppConfig,
    stats: &StreamStats,
    snap: &ProcessSnapshot,
    log_tail: &str,
) -> String {
    let (w, h) = cfg.preset.dimensions();
    let fps_cfg = cfg.preset.fps();
    let up = stats.uptime_secs();
    let uh = up / 3600;
    let um = (up % 3600) / 60;
    let us = up % 60;
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let stream_key_set = !cfg.stream_key.trim().is_empty();
    let twitch_signed_in = !cfg.twitch_access_token.trim().is_empty();
    let twitch_login = if cfg.twitch_login.trim().is_empty() {
        "<none>"
    } else {
        cfg.twitch_login.as_str()
    };

    let mut out = String::with_capacity(2048);
    out.push_str(&format!(
        "=== NulKast {} Diagnostic Report ===\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str(&format!(
        "System: {}/{} | logical_cores={logical_cores}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!(
        "Paths: config={} | log={}\n",
        AppConfig::config_path().display(),
        AppConfig::log_path().display()
    ));
    out.push_str(&format!(
        "State: {:?} ({}) | uptime={uh:02}:{um:02}:{us:02}\n",
        stats.state(),
        stats.status_message()
    ));
    out.push_str(&format!("Encoder: {}\n", stats.encoder_name()));
    out.push_str(&format!(
        "Video: preset={:?} ({w}x{h}@{fps_cfg}fps) | cfg={}kbps | target={}kbps | live={}kbps | fps={:.1} | encode={:.1}ms | encoded={} | dropped={} | bytes_sent={}\n",
        cfg.preset,
        cfg.video_bitrate_kbps,
        stats.target_bitrate_kbps(),
        stats.bitrate_kbps(),
        stats.fps(),
        stats.encode_ms(),
        stats.frames_encoded.load(Ordering::Relaxed),
        stats.frames_dropped.load(Ordering::Relaxed),
        stats.bytes_sent.load(Ordering::Relaxed),
    ));
    out.push_str(&format!(
        "Audio: mode={:?} | bitrate={}kbps | mic_enabled={} | game_muted={} | mic_muted={} | game_peak={:.1}dB | mic_peak={:.1}dB\n",
        cfg.audio_mode,
        cfg.audio_bitrate_kbps,
        cfg.mic_enabled,
        cfg.game_muted,
        cfg.mic_muted,
        stats.game_peak_db(),
        stats.mic_peak_db(),
    ));
    out.push_str(&format!(
        "Ingest: url={} | dry_run={} | stream_key_set={} | twitch_signed_in={} | twitch_login={}\n",
        cfg.ingest_url, cfg.dry_run_local_test, stream_key_set, twitch_signed_in, twitch_login
    ));
    out.push_str(&format!(
        "Process: cpu={:.2}% ({:.2} cores) | ram_ws={:.1} MB | ram_priv={:.1} MB | handles={}\n",
        snap.cpu_sys_pct, snap.cpu_cores, snap.working_set_mb, snap.private_mb, snap.handles
    ));

    if !log_tail.trim().is_empty() {
        out.push_str("\n--- Recent Log Tail ---\n");
        out.push_str(log_tail);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::StreamState;

    #[test]
    fn diag_report_includes_telemetry_and_redacts_secrets() {
        let mut cfg = AppConfig::default();
        cfg.stream_key = "live_000000000_EXAMPLE_STREAM_KEY_DO_NOT_LEAK".to_string();
        cfg.twitch_access_token = "oauth_access_secret_token_99999".to_string();
        cfg.twitch_refresh_token = "oauth_refresh_secret_token_88888".to_string();
        cfg.twitch_login = "example_streamer".to_string();

        let stats = StreamStats::new();
        stats.set_state(StreamState::Live, "Streaming live to Twitch (RTMPS)");
        stats.set_encoder_name("NVIDIA NVENC D3D11 (P5 HQ + Spatial AQ + 2-Pass)");
        stats.set_fps(60.0);
        stats.set_bitrate_kbps(5980);
        stats.set_target_bitrate_kbps(6000);
        stats.set_encode_ms(2.1);
        stats.frames_encoded.store(3600, Ordering::Relaxed);
        stats.frames_dropped.store(0, Ordering::Relaxed);

        let snap = ProcessSnapshot {
            cpu_sys_pct: 0.85,
            cpu_cores: 0.20,
            working_set_mb: 178.5,
            private_mb: 112.3,
            handles: 614,
        };

        let report = format_diag_report(&cfg, &stats, &snap, "INFO test log line");

        assert!(report.contains("NulKast"));
        assert!(report.contains("NVIDIA NVENC D3D11"));
        assert!(report.contains("stream_key_set=true"));
        assert!(report.contains("twitch_signed_in=true"));
        assert!(report.contains("twitch_login=example_streamer"));
        assert!(report.contains("ram_ws=178.5 MB"));
        assert!(report.contains("handles=614"));
        assert!(report.contains("INFO test log line"));

        assert!(!report.contains(&cfg.stream_key));
        assert!(!report.contains(&cfg.twitch_access_token));
        assert!(!report.contains(&cfg.twitch_refresh_token));
    }
}
