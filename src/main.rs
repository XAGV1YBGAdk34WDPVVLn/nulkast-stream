#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Hint NVIDIA Optimus hybrid laptops to route this process to the discrete NVIDIA GPU.
#[cfg(windows)]
#[no_mangle]
#[allow(non_upper_case_globals)]
pub static NvOptimusEnablement: u32 = 1;

/// Hint AMD PowerXpress / Enduro hybrid laptops to route this process to the discrete Radeon GPU.
#[cfg(windows)]
#[no_mangle]
#[allow(non_upper_case_globals)]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

mod abr;
mod audio;
mod config;
mod diag;
mod icon;
mod pipeline;
mod platform;
mod protocol;
mod standby;
mod stats;
mod twitch;
mod ui;

use eframe::egui;

fn init_logging() -> std::path::PathBuf {
    let log_path = config::AppConfig::log_path();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "nulkast=info".into());

    let file_opt = (|| -> std::io::Result<std::fs::File> {
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(&log_path) {
            if meta.len() > MAX_LOG_BYTES {
                let rot1 = log_path.with_extension("log.1");
                let rot2 = log_path.with_extension("log.2");
                if rot1.exists() {
                    let _ = std::fs::rename(&rot1, &rot2);
                }
                let _ = std::fs::rename(&log_path, &rot1);
            }
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
    })();

    if let Ok(file) = file_opt {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_thread_names(true)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_thread_names(true)
            .init();
    }

    std::panic::set_hook(Box::new(|info| {
        let current = std::thread::current();
        let thread_name = current.name().unwrap_or("<unnamed>");
        if let Some(loc) = info.location() {
            tracing::error!(
                "PANIC on thread '{thread_name}' at {}:{}:{}: {info}",
                loc.file(),
                loc.line(),
                loc.column()
            );
        } else {
            tracing::error!("PANIC on thread '{thread_name}': {info}");
        }
    }));

    log_path
}

#[derive(Default, Debug)]
struct CliArgs {
    diag: bool,
    no_ui: bool,
    list_sources: bool,
    window_filter: Option<String>,
    dry_run_override: Option<bool>,
    auto_start: bool,
    headless_secs: Option<u64>,
    update_channel: bool,
    twitch_title: Option<String>,
    twitch_category: Option<String>,
    twitch_tags: Option<String>,
    twitch_lang: Option<String>,
}

fn parse_cli() -> CliArgs {
    let mut args = std::env::args().skip(1);
    let mut cli = CliArgs::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--diag" => cli.diag = true,
            "--no-ui" => cli.no_ui = true,
            "--list-sources" => cli.list_sources = true,
            "--dry-run" => cli.dry_run_override = Some(true),
            "--live" => cli.dry_run_override = Some(false),
            "--auto-start" => cli.auto_start = true,
            "--window" => cli.window_filter = args.next(),
            "--headless" => {
                cli.headless_secs = args.next().and_then(|s| s.parse::<u64>().ok());
            }
            "--update-channel" => cli.update_channel = true,
            "--title" => cli.twitch_title = args.next(),
            "--category" => cli.twitch_category = args.next(),
            "--tags" => cli.twitch_tags = args.next(),
            "--lang" => cli.twitch_lang = args.next(),
            _ => {}
        }
    }
    cli
}

fn run_diag_cli() {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::{Duration, Instant};

    let cfg = config::AppConfig::load();
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let (w, h) = cfg.preset.dimensions();
    let fps = cfg.preset.fps();
    let stream_key_set = !cfg.stream_key.trim().is_empty();
    let twitch_signed_in = !cfg.twitch_access_token.trim().is_empty();
    let twitch_login = if cfg.twitch_login.trim().is_empty() {
        "<none>"
    } else {
        cfg.twitch_login.as_str()
    };

    tracing::info!(
        "DIAG system: version={}, os={}/{}, logical_cores={logical_cores}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    tracing::info!(
        "DIAG paths: config={}, log={}",
        config::AppConfig::config_path().display(),
        config::AppConfig::log_path().display()
    );
    tracing::info!(
        "DIAG config: preset={:?} ({w}x{h}@{fps}fps), video={}kbps, audio={}kbps ({:?}, mic={}), dry_run={}",
        cfg.preset,
        cfg.video_bitrate_kbps,
        cfg.audio_bitrate_kbps,
        cfg.audio_mode,
        cfg.mic_enabled,
        cfg.dry_run_local_test
    );
    tracing::info!(
        "DIAG ingest: url={}, stream_key_set={stream_key_set}, twitch_signed_in={twitch_signed_in}, twitch_login={twitch_login}",
        cfg.ingest_url
    );

    let sources = platform::enumerate_sources();
    tracing::info!("DIAG capture_sources: count={}", sources.len());
    for (i, src) in sources.iter().enumerate() {
        tracing::info!("DIAG source[{i}]: {}", src.label);
    }

    let mut sampler = diag::ProcessSampler::new();
    let snap = sampler.sample();
    tracing::info!(
        "DIAG process: ram_ws={:.1}MB, ram_priv={:.1}MB, handles={}",
        snap.working_set_mb,
        snap.private_mb,
        snap.handles
    );

    match protocol::rtmp::RtmpEndpoint::parse(&cfg.ingest_url) {
        Ok(ep) => {
            let addr_str = format!("{}:{}", ep.host, ep.port);
            let t0 = Instant::now();
            match addr_str.to_socket_addrs() {
                Ok(mut addrs) => {
                    if let Some(sock_addr) = addrs.next() {
                        match TcpStream::connect_timeout(&sock_addr, Duration::from_secs(3)) {
                            Ok(_stream) => {
                                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                                tracing::info!(
                                    "DIAG ingest_tcp_probe: OK host={} ({sock_addr}) tcp={ms:.1}ms",
                                    ep.host
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "DIAG ingest_tcp_probe: FAILED host={} ({sock_addr}): {e}",
                                    ep.host
                                );
                            }
                        }
                    } else {
                        tracing::warn!("DIAG ingest_tcp_probe: DNS returned no addresses for {addr_str}");
                    }
                }
                Err(e) => {
                    tracing::warn!("DIAG ingest_tcp_probe: DNS lookup failed for {addr_str}: {e}");
                }
            }
        }
        Err(e) => {
            tracing::warn!("DIAG ingest_tcp_probe: invalid ingest URL '{}': {e:#}", cfg.ingest_url);
        }
    }
}

fn main() -> eframe::Result<()> {
    let log_path = init_logging();
    let cli = parse_cli();
    tracing::info!(
        "=== NulKast {} starting (log: {}, cli={cli:?}) ===",
        env!("CARGO_PKG_VERSION"),
        log_path.display()
    );
    platform::disable_power_throttling();

    if cli.diag {
        run_diag_cli();
        return Ok(());
    }

    if cli.list_sources {
        let sources = platform::enumerate_sources();
        for (i, src) in sources.iter().enumerate() {
            tracing::info!("source[{i}]: {}", src.label);
        }
        return Ok(());
    }

    if cli.update_channel {
        let mut cfg = config::AppConfig::load();
        if cfg.twitch_access_token.is_empty() || cfg.twitch_user_id.is_empty() {
            tracing::error!("Not signed in to Twitch; sign in via Card 4 first");
            std::process::exit(2);
        }
        let orig_at = cfg.twitch_access_token.clone();
        let orig_rt = cfg.twitch_refresh_token.clone();
        let mut client = match twitch::TwitchClient::new(
            cfg.twitch_client_id.clone(),
            orig_at.clone(),
            orig_rt.clone(),
        ) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Twitch client init failed: {e:#}");
                std::process::exit(1);
            }
        };
        let current = client
            .get_channel_info(&cfg.twitch_user_id)
            .unwrap_or_default();

        let title = match cli.twitch_title {
            Some(t) => t.trim().chars().take(140).collect(),
            None => current.title,
        };
        let (game_id, game_name) = match cli.twitch_category {
            Some(query) => {
                match client.search_categories(&query) {
                    Ok(items) => {
                        let q_lower = query.trim().to_ascii_lowercase();
                        if let Some(chosen) = items
                            .iter()
                            .find(|it| it.name.to_ascii_lowercase() == q_lower)
                            .or_else(|| items.first())
                        {
                            (chosen.id.clone(), chosen.name.clone())
                        } else {
                            tracing::warn!(
                                "No Twitch category matched '{query}'; keeping '{}'",
                                current.game_name
                            );
                            (current.game_id, current.game_name)
                        }
                    }
                    Err(e) => {
                        tracing::error!("Twitch category search failed: {e:#}");
                        std::process::exit(1);
                    }
                }
            }
            None => (current.game_id, current.game_name),
        };
        let tags = match cli.twitch_tags {
            Some(csv) => twitch::parse_tags(&csv),
            None => current.tags,
        };
        let broadcaster_language = match cli.twitch_lang {
            Some(l) => l.trim().to_ascii_lowercase(),
            None => current.broadcaster_language,
        };

        let req = twitch::ChannelUpdateRequest {
            title: title.clone(),
            game_id: game_id.clone(),
            broadcaster_language: broadcaster_language.clone(),
            tags: tags.clone(),
        };
        if let Err(e) = client.update_channel_info(&cfg.twitch_user_id, &req) {
            tracing::error!("Twitch channel update failed: {e:#}");
            std::process::exit(1);
        }
        let (nat, nrt) = client.tokens();
        if nat != orig_at || nrt != orig_rt {
            cfg.twitch_access_token = nat.to_string();
            cfg.twitch_refresh_token = nrt.to_string();
            let _ = cfg.save();
        }
        tracing::info!(
            "Twitch channel updated for @{}: title='{}', category='{}' (id={}), tags={:?}, lang='{}'",
            cfg.twitch_login,
            title,
            game_name,
            game_id,
            tags,
            broadcaster_language
        );
        return Ok(());
    }

    if cli.no_ui || cli.headless_secs.is_some() {
        let mut cfg = config::AppConfig::load();
        if let Some(dr) = cli.dry_run_override {
            cfg.dry_run_local_test = dr;
        }
        if !cfg.dry_run_local_test && cfg.stream_key.trim().is_empty() {
            tracing::error!(
                "No Twitch Stream Key configured; set it in the UI or pass --dry-run"
            );
            std::process::exit(2);
        }
        let sources = platform::enumerate_sources();
        let chosen = if let Some(ref needle) = cli.window_filter {
            platform::find_source_by_title_key(&sources, needle)
                .cloned()
                .or_else(|| {
                    Some(platform::CaptureSource {
                        label: needle.clone(),
                        target: platform::CaptureTarget::WaitForWindow {
                            title_pattern: needle.clone(),
                        },
                    })
                })
        } else {
            sources.first().cloned()
        };
        let Some(src) = chosen else {
            tracing::error!("No matching capture source found (filter={:?})", cli.window_filter);
            std::process::exit(2);
        };
        if let Some(secs) = cli.headless_secs {
            tracing::info!("Headless run ({secs}s) using source: {}", src.label);
        } else {
            tracing::info!("No-UI continuous streaming mode using source: {}", src.label);
        }

        static CONSOLE_STOP: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        #[cfg(windows)]
        {
            extern "system" {
                fn SetConsoleCtrlHandler(
                    handler: Option<unsafe extern "system" fn(u32) -> i32>,
                    add: i32,
                ) -> i32;
            }
            unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
                CONSOLE_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
                1
            }
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);
            }
        }

        let stats = std::sync::Arc::new(stats::StreamStats::new());
        stats.sync_audio_controls(
            cfg.game_volume,
            cfg.game_muted,
            cfg.mic_volume,
            cfg.mic_muted,
            cfg.mic_noise_gate_db,
        );
        let mut pipeline =
            pipeline::StreamPipeline::start(cfg, src.target, src.label, stats.clone());
        if let Some(secs) = cli.headless_secs {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while std::time::Instant::now() < deadline
                && !pipeline.is_stopped()
                && !CONSOLE_STOP.load(std::sync::atomic::Ordering::Relaxed)
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        } else {
            while !pipeline.is_stopped()
                && !CONSOLE_STOP.load(std::sync::atomic::Ordering::Relaxed)
            {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        pipeline.request_stop();
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < stop_deadline && !pipeline.all_finished() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = pipeline.finish_if_done(&stats);
        let encoded = stats.frames_encoded.load(std::sync::atomic::Ordering::Relaxed);
        let dropped = stats.frames_dropped.load(std::sync::atomic::Ordering::Relaxed);
        let sent = stats.bytes_sent.load(std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            "Headless summary: state={:?}, encoder='{}', encoded={encoded}, dropped={dropped}, bytes_sent={sent}, fps={:.1}, bitrate={}kbps, status='{}'",
            stats.state(),
            stats.encoder_name(),
            stats.fps(),
            stats.bitrate_kbps(),
            stats.status_message()
        );
        std::process::exit(if encoded > 0 { 0 } else { 1 });
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("NulKast — Zero-Copy NVIDIA Game Streamer")
            .with_icon(icon::app_icon())
            .with_inner_size([760.0, 790.0])
            .with_min_inner_size([660.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "NulKast",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(18, 20, 25);
            visuals.window_fill = egui::Color32::from_rgb(22, 24, 30);
            visuals.override_text_color = Some(egui::Color32::from_rgb(232, 236, 244));
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, visuals);
            Ok(Box::new(ui::NulKastApp::new_with_cli(
                cli.window_filter,
                cli.dry_run_override,
                cli.auto_start,
            )))
        }),
    )
}
