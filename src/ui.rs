use crate::config::{AppConfig, AudioCaptureMode, VideoPreset, TWITCH_INGEST_SERVERS};
use crate::pipeline::StreamPipeline;
use crate::platform::{enumerate_sources, CaptureSource};
use crate::stats::{StreamState, StreamStats};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub struct NulKastApp {
    cfg: AppConfig,
    sources: Vec<CaptureSource>,
    selected_source_idx: usize,
    show_stream_key: bool,
    stats: Arc<StreamStats>,
    pipeline: Option<StreamPipeline>,
}

impl NulKastApp {
    pub fn new() -> Self {
        let cfg = AppConfig::load();
        let sources = enumerate_sources();
        let stats = Arc::new(StreamStats::new());
        stats.sync_audio_controls(
            cfg.game_volume,
            cfg.game_muted,
            cfg.mic_volume,
            cfg.mic_muted,
            cfg.mic_noise_gate_db,
        );
        Self {
            cfg,
            sources,
            selected_source_idx: 0,
            show_stream_key: false,
            stats,
            pipeline: None,
        }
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
        let Some(source) = self.sources.get(self.selected_source_idx).cloned() else {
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
        self.pipeline = Some(StreamPipeline::start(
            self.cfg.clone(),
            source.target,
            self.stats.clone(),
        ));
    }

    fn stop_stream(&mut self) {
        if let Some(p) = self.pipeline.take() {
            p.stop(&self.stats);
        }
    }
}

impl Drop for NulKastApp {
    fn drop(&mut self) {
        self.stop_stream();
        let _ = self.cfg.save();
    }
}

impl eframe::App for NulKastApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Automatically reclaim pipeline if background threads stopped due to an error
        if self.pipeline.as_ref().is_some_and(|p| p.is_stopped()) {
            if let Some(p) = self.pipeline.take() {
                p.stop(&self.stats);
            }
        }

        // Keep telemetry & audio meters smooth at ~20 Hz while running, idle otherwise
        if self.is_running() {
            ctx.request_repaint_after(Duration::from_millis(50));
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
                        .color(Color32::GRAY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let pill_color = match state {
                        StreamState::Live => Color32::from_rgb(220, 45, 65),
                        StreamState::DryRun => Color32::from_rgb(45, 165, 120),
                        StreamState::Connecting | StreamState::Reconnecting => {
                            Color32::from_rgb(215, 150, 35)
                        }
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
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("telemetry").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let btn_text = if running { "STOP STREAM" } else { "GO LIVE" };
                let btn_color = if running {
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
                .min_size(Vec2::new(145.0, 36.0));

                if ui.add(btn).clicked() {
                    if running {
                        self.stop_stream();
                    } else {
                        self.start_stream();
                    }
                }

                ui.add_space(12.0);
                ui.vertical(|ui| {
                    let up = self.stats.uptime_secs();
                    let h = up / 3600;
                    let m = (up % 3600) / 60;
                    let s = up % 60;
                    ui.horizontal(|ui| {
                        ui.label(format!("Time: {h:02}:{m:02}:{s:02}"));
                        ui.separator();
                        ui.label(format!("FPS: {:.1}", self.stats.fps()));
                        ui.separator();
                        ui.label(format!("Bitrate: {} kbps", self.stats.bitrate_kbps()));
                        ui.separator();
                        ui.label(format!("Encode: {:.1} ms", self.stats.encode_ms()));
                        ui.separator();
                        ui.label(format!(
                            "Dropped: {}",
                            self.stats.frames_dropped.load(Ordering::Relaxed)
                        ));
                    });
                    ui.label(
                        RichText::new(format!(
                            "{}  |  Encoder: {}",
                            self.stats.status_message(),
                            self.stats.encoder_name()
                        ))
                        .size(11.5)
                        .color(Color32::LIGHT_GRAY),
                    );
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
                            egui::ComboBox::from_id_salt("capture_source")
                                .width(440.0)
                                .selected_text(current_label)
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
                            ui.label("Audio Source:");
                            egui::ComboBox::from_id_salt("audio_mode")
                                .width(280.0)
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
                            egui::ComboBox::from_id_salt("ingest_server")
                                .width(380.0)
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
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.ingest_url)
                                    .desired_width(380.0)
                                    .hint_text("rtmps://ingest.global-contribute.live-video.net:443/app"),
                            );
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Stream Key:   ");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.stream_key)
                                    .password(!self.show_stream_key)
                                    .desired_width(340.0)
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
                            egui::ComboBox::from_id_salt("video_preset")
                                .width(340.0)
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
            });
        });
    }
}

fn section_card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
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
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), egui::Sense::hover());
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
