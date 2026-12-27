mod twitch_panel;

use crate::config::{AppConfig, AudioCaptureMode, VideoPreset, TWITCH_INGEST_SERVERS};
use crate::diag;
use crate::pipeline::StreamPipeline;
use crate::platform::{enumerate_sources, find_source_by_title_key, CaptureSource, CaptureTarget};
use crate::stats::{StreamState, StreamStats};
use crate::twitch::{CategoryItem, ChannelInfo};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) enum TwitchUiEvent {
    DeviceCodeReady {
        user_code: String,
        verification_uri: String,
    },
    SignedIn {
        access_token: String,
        refresh_token: String,
        user_id: String,
        login: String,
        channel: ChannelInfo,
        stream_key: Option<String>,
    },
    TokensRefreshed {
        access_token: String,
        refresh_token: String,
    },
    ChannelLoaded(ChannelInfo),
    ChannelUpdated(String),
    CategoriesFound(Vec<CategoryItem>),
    StreamKeySynced(String),
    LiveViewerCount(Option<u64>),
    MarkerCreated,
    Error(String),
}

pub struct NulKastApp {
    pub(super) cfg: AppConfig,
    sources: Vec<CaptureSource>,
    selected_source_idx: usize,
    watch_window_input: String,
    show_stream_key: bool,
    stats: Arc<StreamStats>,
    pipeline: Option<StreamPipeline>,
    process_sampler: diag::ProcessSampler,
    diag_copied_at: Option<Instant>,

    // Twitch API state
    pub(super) twitch_tx: Sender<TwitchUiEvent>,
    pub(super) twitch_rx: Receiver<TwitchUiEvent>,
    pub(super) twitch_busy: bool,
    pub(super) twitch_status: String,
    pub(super) twitch_auth_code: Option<(String, String)>,
    pub(super) twitch_opened_browser: bool,
    pub(super) twitch_title: String,
    pub(super) twitch_game_id: String,
    pub(super) twitch_game_name: String,
    pub(super) twitch_category_query: String,
    pub(super) twitch_category_results: Vec<CategoryItem>,
    pub(super) twitch_tags_input: String,
    pub(super) twitch_lang: String,
    pub(super) twitch_viewer_count: Option<u64>,
    pub(super) last_viewer_poll: Instant,
}

impl NulKastApp {
    pub fn new_with_cli(
        window_filter: Option<String>,
        dry_run_override: Option<bool>,
        auto_start: bool,
    ) -> Self {
        let mut cfg = AppConfig::load();
        if let Some(dr) = dry_run_override {
            cfg.dry_run_local_test = dr;
        }
        let mut sources = enumerate_sources();
        let watch_window_input = window_filter.clone().unwrap_or_default();
        let selected_source_idx = if let Some(ref needle) = window_filter {
            if let Some(pos) = find_source_by_title_key(&sources, needle)
                .and_then(|matched| sources.iter().position(|s| s.target == matched.target))
            {
                pos
            } else {
                sources.insert(
                    0,
                    CaptureSource {
                        label: format!("[Wait / Vibing] {needle}"),
                        target: CaptureTarget::WaitForWindow {
                            title_pattern: needle.clone(),
                        },
                    },
                );
                0
            }
        } else {
            0
        };
        let stats = Arc::new(StreamStats::new());
        stats.sync_audio_controls(
            cfg.game_volume,
            cfg.game_muted,
            cfg.mic_volume,
            cfg.mic_muted,
            cfg.mic_noise_gate_db,
        );
        let (twitch_tx, twitch_rx) = unbounded();
        let mut app = Self {
            cfg,
            sources,
            selected_source_idx,
            watch_window_input,
            show_stream_key: false,
            stats,
            pipeline: None,
            process_sampler: diag::ProcessSampler::new(),
            diag_copied_at: None,
            twitch_tx,
            twitch_rx,
            twitch_busy: false,
            twitch_status: String::new(),
            twitch_auth_code: None,
            twitch_opened_browser: false,
            twitch_title: String::new(),
            twitch_game_id: String::new(),
            twitch_game_name: String::new(),
            twitch_category_query: String::new(),
            twitch_category_results: Vec::new(),
            twitch_tags_input: String::new(),
            twitch_lang: "en".to_string(),
            twitch_viewer_count: None,
            last_viewer_poll: Instant::now() - Duration::from_secs(60),
        };
        if app.is_twitch_signed_in() {
            app.spawn_load_channel();
        }
        if auto_start {
            app.start_stream();
        }
        app
    }

    fn refresh_sources(&mut self) {
        let prev_label = self
            .sources
            .get(self.selected_source_idx)
            .map(|s| s.label.clone());
        self.sources = enumerate_sources();
        self.selected_source_idx = prev_label
            .and_then(|lbl| self.sources.iter().position(|s| s.label == lbl))
            .unwrap_or(0);
    }

    fn is_running(&self) -> bool {
        self.pipeline.is_some()
    }

    fn start_stream(&mut self) {
        if self.pipeline.is_some() {
            return;
        }
        let mut start_target: Option<(CaptureTarget, String)> = None;
        if let Some(prev) = self.sources.get(self.selected_source_idx).cloned() {
            match prev.target {
                CaptureTarget::WaitForWindow { ref title_pattern } => {
                    self.sources = enumerate_sources();
                    if let Some(found) = find_source_by_title_key(&self.sources, title_pattern) {
                        start_target = Some((found.target.clone(), title_pattern.clone()));
                    } else {
                        start_target = Some((prev.target.clone(), title_pattern.clone()));
                    }
                    self.sources.insert(0, prev);
                    self.selected_source_idx = 0;
                }
                CaptureTarget::Window { .. } => {
                    let prev_title = prev
                        .label
                        .rsplit_once(" (PID ")
                        .map(|(t, _)| t.to_string())
                        .unwrap_or_else(|| prev.label.clone());
                    self.sources = enumerate_sources();
                    if let Some(idx) = self
                        .sources
                        .iter()
                        .position(|s| s.label == prev.label || s.target == prev.target)
                        .or_else(|| {
                            find_source_by_title_key(&self.sources, &prev_title)
                                .and_then(|m| self.sources.iter().position(|s| s.target == m.target))
                        })
                    {
                        self.selected_source_idx = idx;
                        let s = &self.sources[idx];
                        start_target = Some((s.target.clone(), s.label.clone()));
                    } else {
                        let wait_target = CaptureTarget::WaitForWindow {
                            title_pattern: prev_title.clone(),
                        };
                        self.sources.insert(
                            0,
                            CaptureSource {
                                label: format!("[Wait / Vibing] {prev_title}"),
                                target: wait_target.clone(),
                            },
                        );
                        self.selected_source_idx = 0;
                        start_target = Some((wait_target, prev_title));
                    }
                }
                CaptureTarget::Monitor { .. } => {
                    start_target = Some((prev.target.clone(), prev.label.clone()));
                }
            }
        }
        let Some((target, target_label)) = start_target else {
            self.stats
                .set_state(StreamState::Error, "No capture window or display selected");
            return;
        };
        if !self.cfg.dry_run_local_test && self.cfg.stream_key.trim().is_empty() {
            self.stats.set_state(
                StreamState::Error,
                "Paste your Twitch Stream Key first (or enable Dry Run Local Benchmark)",
            );
            return;
        }
        let _ = self.cfg.save();
        tracing::info!(
            "UI start_stream: target='{}', preset={:?}, bitrate={}kbps, dry_run={}",
            target_label,
            self.cfg.preset,
            self.cfg.video_bitrate_kbps,
            self.cfg.dry_run_local_test
        );
        self.pipeline = Some(StreamPipeline::start(
            self.cfg.clone(),
            target,
            target_label,
            self.stats.clone(),
        ));
    }

    fn stop_stream(&mut self) {
        if let Some(ref p) = self.pipeline {
            tracing::info!("UI stop_stream requested");
            p.request_stop();
            if self.stats.state() != StreamState::Error {
                self.stats
                    .set_state(StreamState::Stopping, "Stopping stream...");
            }
        }
    }

    fn open_log_file(&self, ctx: &egui::Context) {
        let log_path = AppConfig::log_path();
        tracing::info!("UI Open Log clicked ({})", log_path.display());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", &log_path.to_string_lossy()])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            let _ = ctx;
        }
        #[cfg(not(windows))]
        {
            ctx.open_url(egui::OpenUrl::new_tab(format!(
                "file://{}",
                log_path.display()
            )));
        }
    }
}

impl Drop for NulKastApp {
    fn drop(&mut self) {
        if let Some(p) = self.pipeline.take() {
            p.stop_nonblocking(self.stats.clone());
        }
        let _ = self.cfg.save();
    }
}

impl eframe::App for NulKastApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Non-blocking reclaim of finished pipeline threads (UI never freezes on stop!)
        if let Some(ref mut p) = self.pipeline {
            if p.is_stopped() && p.finish_if_done(&self.stats) {
                self.pipeline = None;
            }
        }

        // Drain background Twitch API events
        self.poll_twitch_events(ctx);

        // Adaptive UI repaint throttling so background OpenGL stays near-idle while gaming
        if self.twitch_busy || self.twitch_auth_code.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.is_running() {
            let (minimized, focused) = ctx.input(|i| {
                (
                    i.viewport().minimized.unwrap_or(false),
                    i.focused,
                )
            });
            let interval_ms = if minimized {
                500
            } else if !focused {
                200
            } else {
                66
            };
            ctx.request_repaint_after(Duration::from_millis(interval_ms));
        }

        // Poll Twitch viewer count every 30s while live
        if self.stats.state() == StreamState::Live
            && self.is_twitch_signed_in()
            && self.last_viewer_poll.elapsed() >= Duration::from_secs(30)
        {
            self.spawn_poll_viewers();
        }

        // Sync live audio controls into lock-free atomics
        self.stats.sync_audio_controls(
            self.cfg.game_volume,
            self.cfg.game_muted,
            self.cfg.mic_volume,
            self.cfg.mic_muted,
            self.cfg.mic_noise_gate_db,
        );

        let running = self.is_running();
        let state = self.stats.state();

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("NULKAST")
                        .strong()
                        .size(20.0)
                        .color(Color32::from_rgb(169, 112, 255)),
                );
                ui.label(
                    RichText::new("Zero-Copy NVIDIA Game Streamer")
                        .size(12.0)
                        .color(Color32::from_rgb(165, 172, 188)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let pill_color = match state {
                        StreamState::Live => Color32::from_rgb(220, 45, 65),
                        StreamState::DryRun => Color32::from_rgb(45, 165, 120),
                        StreamState::Connecting
                        | StreamState::Reconnecting
                        | StreamState::Stopping => Color32::from_rgb(215, 150, 35),
                        StreamState::Error => Color32::from_rgb(190, 50, 50),
                        StreamState::Idle => Color32::from_rgb(70, 75, 85),
                    };
                    egui::Frame::NONE
                        .fill(pill_color)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(10, 3))
                        .show(ui, |ui| {
                            ui.label(RichText::new(state.label()).strong().color(Color32::WHITE));
                        });
                    ui.add_space(4.0);
                    if ui
                        .small_button("Open Log")
                        .on_hover_ui(|ui| {
                            ui.label(format!("Open {}", AppConfig::log_path().display()));
                        })
                        .clicked()
                    {
                        self.open_log_file(ctx);
                    }
                    let copied_recently = self
                        .diag_copied_at
                        .map(|t| t.elapsed() < Duration::from_secs(2))
                        .unwrap_or(false);
                    let copy_label = if copied_recently {
                        "Copied!"
                    } else {
                        "Copy Diag"
                    };
                    if ui
                        .small_button(copy_label)
                        .on_hover_text(
                            "Copy diagnostic report + last 25 log lines (secrets redacted)",
                        )
                        .clicked()
                    {
                        let snap = self.process_sampler.sample();
                        let tail = diag::read_log_tail(25);
                        let report =
                            diag::format_diag_report(&self.cfg, &self.stats, &snap, &tail);
                        ctx.copy_text(report);
                        self.diag_copied_at = Some(Instant::now());
                        tracing::info!("UI Copy Diag copied redacted diagnostic report to clipboard");
                    }
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("telemetry").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let stopping = state == StreamState::Stopping;
                let btn_text = if stopping {
                    "STOPPING..."
                } else if running {
                    "STOP STREAM"
                } else {
                    "GO LIVE"
                };
                let btn_color = if stopping {
                    Color32::from_rgb(130, 100, 40)
                } else if running {
                    Color32::from_rgb(195, 45, 55)
                } else {
                    Color32::from_rgb(145, 70, 255)
                };
                let btn = egui::Button::new(
                    RichText::new(btn_text)
                        .strong()
                        .size(15.0)
                        .color(Color32::WHITE),
                )
                .fill(btn_color)
                .min_size(Vec2::new(140.0, 36.0));

                if ui.add_enabled(!stopping, btn).clicked() {
                    if running {
                        self.stop_stream();
                    } else {
                        self.start_stream();
                    }
                }

                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    let up = self.stats.uptime_secs();
                    let h = up / 3600;
                    let m = (up % 3600) / 60;
                    let s = up % 60;
                    let cur_bps = self.stats.bitrate_kbps();
                    let tgt_bps = self.stats.target_bitrate_kbps();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.5, 2.0);
                        let sep = |ui: &mut egui::Ui| {
                            ui.label(
                                RichText::new("|")
                                    .color(Color32::from_rgb(90, 96, 110)),
                            );
                        };
                        ui.label(format!("Time: {h:02}:{m:02}:{s:02}"));
                        sep(ui);
                        ui.label(format!("FPS: {:.1}", self.stats.fps()));
                        sep(ui);
                        if tgt_bps > 0 && tgt_bps < self.cfg.video_bitrate_kbps {
                            ui.label(format!("Bitrate: {cur_bps}/{tgt_bps} kbps"));
                        } else {
                            ui.label(format!("Bitrate: {cur_bps} kbps"));
                        }
                        sep(ui);
                        ui.label(format!("Encode: {:.1} ms", self.stats.encode_ms()));
                        sep(ui);
                        ui.label(format!(
                            "Dropped: {}",
                            self.stats.frames_dropped.load(Ordering::Relaxed)
                        ));
                        if let Some(vc) = self.twitch_viewer_count {
                            sep(ui);
                            ui.label(
                                RichText::new(format!("Viewers: {vc}"))
                                    .color(Color32::from_rgb(205, 180, 255)),
                            );
                        }
                    });
                    let status_line = self
                        .stats
                        .with_status_and_encoder(|s, e| format!("{s}  |  Encoder: {e}"));
                    ui.add(
                        egui::Label::new(
                            RichText::new(&status_line)
                                .size(11.5)
                                .color(Color32::from_rgb(185, 192, 206)),
                        )
                        .truncate(),
                    )
                    .on_hover_ui(|ui| {
                        ui.label(&status_line);
                        ui.label(format!(
                            "Log file: {}",
                            crate::config::AppConfig::log_path().display()
                        ));
                    });
                });
            });
            ui.add_space(6.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // 1. Capture Source Card
                section_card(ui, "1. Game / Display Capture", |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        ui.horizontal(|ui| {
                            let current_label = self
                                .sources
                                .get(self.selected_source_idx)
                                .map(|s| s.label.as_str())
                                .unwrap_or("No windows found");
                            let display_label = crate::platform::truncate_label(current_label, 72);
                            let combo_w = (ui.available_width() - 74.0).clamp(240.0, 560.0);
                            egui::ComboBox::from_id_salt("capture_source")
                                .width(combo_w)
                                .truncate()
                                .selected_text(display_label)
                                .show_ui(ui, |ui| {
                                    for (i, src) in self.sources.iter().enumerate() {
                                        ui.selectable_value(
                                            &mut self.selected_source_idx,
                                            i,
                                            &src.label,
                                        );
                                    }
                                });
                            if ui.button("Refresh").clicked() {
                                self.refresh_sources();
                            }
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Watch Window:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.watch_window_input)
                                    .desired_width(240.0)
                                    .hint_text("e.g. MyGame"),
                            );
                            if ui.button("Wait (Vibing)").clicked() {
                                let name = self.watch_window_input.trim().to_string();
                                if !name.is_empty() {
                                    let label = format!("[Wait / Vibing] {name}");
                                    self.sources.retain(|s| s.label != label);
                                    self.sources.insert(
                                        0,
                                        CaptureSource {
                                            label,
                                            target: CaptureTarget::WaitForWindow {
                                                title_pattern: name,
                                            },
                                        },
                                    );
                                    self.selected_source_idx = 0;
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("Audio Source:");
                            egui::ComboBox::from_id_salt("audio_mode")
                                .width(280.0)
                                .truncate()
                                .selected_text(self.cfg.audio_mode.label())
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        AudioCaptureMode::DesktopAudio,
                                        AudioCaptureMode::Disabled,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.cfg.audio_mode,
                                            mode,
                                            mode.label(),
                                        );
                                    }
                                });
                            ui.checkbox(&mut self.cfg.mic_enabled, "Enable Microphone");
                        });
                    });
                });

                ui.add_space(8.0);

                // 2. Live Audio Mixer Card (adjustable while live!)
                section_card(ui, "2. Audio Mixer (Live Adjustable)", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Game / Desktop:");
                        ui.add(
                            egui::Slider::new(&mut self.cfg.game_volume, 0.0..=1.5)
                                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                        );
                        ui.checkbox(&mut self.cfg.game_muted, "Mute");
                    });
                    draw_db_meter(ui, self.stats.game_peak_db());

                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label("Microphone:     ");
                        ui.add(
                            egui::Slider::new(&mut self.cfg.mic_volume, 0.0..=1.5)
                                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                        );
                        ui.checkbox(&mut self.cfg.mic_muted, "Mute");
                    });
                    draw_db_meter(ui, self.stats.mic_peak_db());

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Mic Noise Gate:");
                        ui.add(
                            egui::Slider::new(&mut self.cfg.mic_noise_gate_db, -70.0..=-20.0)
                                .suffix(" dB"),
                        );
                    });
                });

                ui.add_space(8.0);

                // 3. Twitch & Encoder Settings Card
                section_card(ui, "3. Twitch Ingest & NVENC Settings", |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Ingest Server:");
                            let selected_name = TWITCH_INGEST_SERVERS
                                .iter()
                                .find(|s| s.url == self.cfg.ingest_url)
                                .map(|s| s.name)
                                .unwrap_or("Custom RTMP(S)");
                            let field_w = (ui.available_width() - 8.0).clamp(240.0, 480.0);
                            egui::ComboBox::from_id_salt("ingest_server")
                                .width(field_w)
                                .truncate()
                                .selected_text(selected_name)
                                .show_ui(ui, |ui| {
                                    for srv in TWITCH_INGEST_SERVERS {
                                        if ui
                                            .selectable_label(
                                                self.cfg.ingest_url == srv.url,
                                                srv.name,
                                            )
                                            .clicked()
                                        {
                                            self.cfg.ingest_url = srv.url.to_string();
                                        }
                                    }
                                });
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Ingest URL:   ");
                            let field_w = (ui.available_width() - 8.0).clamp(240.0, 480.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.ingest_url)
                                    .desired_width(field_w)
                                    .hint_text(
                                        "rtmps://ingest.global-contribute.live-video.net:443/app",
                                    ),
                            );
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Stream Key:   ");
                            let key_w = (ui.available_width() - 62.0).clamp(200.0, 420.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.stream_key)
                                    .password(!self.show_stream_key)
                                    .desired_width(key_w)
                                    .hint_text("live_xxxxxxxxx_xxxxxxxxxxxxxxxx"),
                            );
                            if ui
                                .button(if self.show_stream_key { "Hide" } else { "Show" })
                                .clicked()
                            {
                                self.show_stream_key = !self.show_stream_key;
                            }
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Video Preset: ");
                            let preset_w = (ui.available_width() - 8.0).clamp(240.0, 420.0);
                            egui::ComboBox::from_id_salt("video_preset")
                                .width(preset_w)
                                .truncate()
                                .selected_text(self.cfg.preset.label())
                                .show_ui(ui, |ui| {
                                    for p in VideoPreset::ALL {
                                        if ui
                                            .selectable_label(self.cfg.preset == p, p.label())
                                            .clicked()
                                        {
                                            self.cfg.preset = p;
                                            self.cfg.video_bitrate_kbps = p.default_bitrate_kbps();
                                        }
                                    }
                                });
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Bitrate (CBR):");
                            ui.add(
                                egui::Slider::new(&mut self.cfg.video_bitrate_kbps, 2000..=8000)
                                    .suffix(" kbps"),
                            );
                        });

                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.cfg.dry_run_local_test,
                            "Dry Run / Local GPU Benchmark (tests WGC + NVENC + WASAPI without uploading)",
                        );
                    });
                });

                ui.add_space(8.0);

                // 4. Twitch Channel Card (always editable, even while live!)
                self.draw_twitch_channel_card(ctx, ui, state);
            });
        });
    }
}

pub(super) fn section_card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .fill(Color32::from_rgb(28, 30, 36))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(52, 56, 66)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .strong()
                    .size(13.5)
                    .color(Color32::from_rgb(215, 220, 230)),
            );
            ui.add_space(6.0);
            body(ui);
        });
}

fn draw_db_meter(ui: &mut egui::Ui, db: f32) {
    let norm = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, Color32::from_rgb(18, 20, 24));

    if norm > 0.005 {
        let mut fill = rect;
        fill.set_width(rect.width() * norm);
        let color = if db > -6.0 {
            Color32::from_rgb(235, 65, 65)
        } else if db > -18.0 {
            Color32::from_rgb(235, 195, 55)
        } else {
            Color32::from_rgb(60, 200, 115)
        };
        painter.rect_filled(fill, 3.0, color);
    }
}
