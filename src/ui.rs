use crate::config::{AppConfig, AudioCaptureMode, VideoPreset, TWITCH_INGEST_SERVERS};
use crate::pipeline::StreamPipeline;
use crate::platform::{enumerate_sources, find_source_by_title_key, CaptureSource, CaptureTarget};
use crate::stats::{StreamState, StreamStats};
use crate::twitch::{self, CategoryItem, ChannelInfo, ChannelUpdateRequest, TwitchClient};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

enum TwitchUiEvent {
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
    cfg: AppConfig,
    sources: Vec<CaptureSource>,
    selected_source_idx: usize,
    watch_window_input: String,
    show_stream_key: bool,
    stats: Arc<StreamStats>,
    pipeline: Option<StreamPipeline>,

    // Twitch API state
    twitch_tx: Sender<TwitchUiEvent>,
    twitch_rx: Receiver<TwitchUiEvent>,
    twitch_busy: bool,
    twitch_status: String,
    twitch_auth_code: Option<(String, String)>, // (user_code, verification_uri)
    twitch_opened_browser: bool,
    twitch_title: String,
    twitch_game_id: String,
    twitch_game_name: String,
    twitch_category_query: String,
    twitch_category_results: Vec<CategoryItem>,
    twitch_tags_input: String,
    twitch_lang: String,
    twitch_viewer_count: Option<u64>,
    last_viewer_poll: Instant,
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

    fn is_twitch_signed_in(&self) -> bool {
        !self.cfg.twitch_access_token.is_empty() && !self.cfg.twitch_user_id.is_empty()
    }

    fn apply_channel_info(&mut self, info: ChannelInfo) {
        self.twitch_title = info.title;
        self.twitch_game_id = info.game_id;
        self.twitch_game_name = info.game_name.clone();
        self.twitch_category_query = info.game_name;
        self.twitch_tags_input = info.tags.join(", ");
        if !info.broadcaster_language.is_empty() {
            self.twitch_lang = info.broadcaster_language;
        }
    }

    fn poll_twitch_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.twitch_rx.try_recv() {
            match ev {
                TwitchUiEvent::DeviceCodeReady {
                    user_code,
                    verification_uri,
                } => {
                    self.twitch_auth_code = Some((user_code, verification_uri.clone()));
                    self.twitch_status = "Waiting for authorization in browser...".to_string();
                    if !self.twitch_opened_browser {
                        self.twitch_opened_browser = true;
                        ctx.open_url(egui::OpenUrl::new_tab(verification_uri));
                    }
                }
                TwitchUiEvent::SignedIn {
                    access_token,
                    refresh_token,
                    user_id,
                    login,
                    channel,
                    stream_key,
                } => {
                    self.cfg.twitch_access_token = access_token;
                    self.cfg.twitch_refresh_token = refresh_token;
                    self.cfg.twitch_user_id = user_id;
                    self.cfg.twitch_login = login.clone();
                    if let Some(sk) = stream_key {
                        if self.cfg.stream_key.trim().is_empty() && !sk.is_empty() {
                            self.cfg.stream_key = sk;
                        }
                    }
                    let _ = self.cfg.save();
                    self.apply_channel_info(channel);
                    self.twitch_auth_code = None;
                    self.twitch_opened_browser = false;
                    self.twitch_busy = false;
                    self.twitch_status = format!("Signed in as @{login}");
                }
                TwitchUiEvent::TokensRefreshed {
                    access_token,
                    refresh_token,
                } => {
                    self.cfg.twitch_access_token = access_token;
                    self.cfg.twitch_refresh_token = refresh_token;
                    let _ = self.cfg.save();
                }
                TwitchUiEvent::ChannelLoaded(info) => {
                    self.apply_channel_info(info);
                    self.twitch_busy = false;
                    self.twitch_status = "Channel info loaded".to_string();
                }
                TwitchUiEvent::ChannelUpdated(msg) => {
                    self.twitch_busy = false;
                    self.twitch_status = msg;
                }
                TwitchUiEvent::CategoriesFound(items) => {
                    self.twitch_busy = false;
                    self.twitch_status = if items.is_empty() {
                        "No categories found".to_string()
                    } else {
                        format!("Found {} categories — click one below", items.len())
                    };
                    self.twitch_category_results = items;
                }
                TwitchUiEvent::StreamKeySynced(sk) => {
                    self.cfg.stream_key = sk;
                    let _ = self.cfg.save();
                    self.twitch_busy = false;
                    self.twitch_status = "Stream key synced & DPAPI-encrypted".to_string();
                }
                TwitchUiEvent::LiveViewerCount(vc) => {
                    self.twitch_viewer_count = vc;
                }
                TwitchUiEvent::MarkerCreated => {
                    self.twitch_busy = false;
                    self.twitch_status = "VOD stream marker created".to_string();
                }
                TwitchUiEvent::Error(e) => {
                    self.twitch_busy = false;
                    self.twitch_auth_code = None;
                    self.twitch_opened_browser = false;
                    self.twitch_status = format!("Twitch error: {e}");
                    tracing::warn!("Twitch API error: {e}");
                }
            }
        }
    }

    fn spawn_device_sign_in(&mut self) {
        if self.twitch_busy {
            return;
        }
        self.twitch_busy = true;
        self.twitch_opened_browser = false;
        self.twitch_status = "Requesting Twitch sign-in code...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();

        thread::spawn(move || {
            let start = match twitch::start_device_auth(&client_id) {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                    return;
                }
            };
            let _ = tx.send(TwitchUiEvent::DeviceCodeReady {
                user_code: start.user_code.clone(),
                verification_uri: start.verification_uri.clone(),
            });

            let poll_interval = Duration::from_secs(start.interval.max(3));
            let deadline = Instant::now() + Duration::from_secs(start.expires_in.min(300));
            let tokens = loop {
                if Instant::now() >= deadline {
                    let _ = tx.send(TwitchUiEvent::Error("Sign-in timed out".to_string()));
                    return;
                }
                thread::sleep(poll_interval);
                match twitch::poll_device_token(&client_id, &start.device_code) {
                    Ok(Some(t)) => break t,
                    Ok(None) => continue,
                    Err(e) => {
                        let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                        return;
                    }
                }
            };

            let mut client = match TwitchClient::new(
                client_id,
                tokens.access_token.clone(),
                tokens.refresh_token.clone(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                    return;
                }
            };
            let user = match client.get_current_user() {
                Ok(u) => u,
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                    return;
                }
            };
            let channel = client.get_channel_info(&user.id).unwrap_or_default();
            let stream_key = client.get_stream_key(&user.id).ok();
            let (at, rt) = client.tokens();
            let _ = tx.send(TwitchUiEvent::SignedIn {
                access_token: at.to_string(),
                refresh_token: rt.to_string(),
                user_id: user.id,
                login: user.login,
                channel,
                stream_key,
            });
        });
    }

    fn spawn_load_channel(&mut self) {
        if self.twitch_busy || !self.is_twitch_signed_in() {
            return;
        }
        self.twitch_busy = true;
        self.twitch_status = "Loading channel info...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at.clone(), rt.clone()) else {
                let _ = tx.send(TwitchUiEvent::Error("TLS init failed".to_string()));
                return;
            };
            match client.get_channel_info(&uid) {
                Ok(info) => {
                    let (nat, nrt) = client.tokens();
                    if nat != at || nrt != rt {
                        let _ = tx.send(TwitchUiEvent::TokensRefreshed {
                            access_token: nat.to_string(),
                            refresh_token: nrt.to_string(),
                        });
                    }
                    let _ = tx.send(TwitchUiEvent::ChannelLoaded(info));
                }
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
            }
        });
    }

    fn spawn_update_channel(&mut self) {
        if self.twitch_busy || !self.is_twitch_signed_in() {
            return;
        }
        self.twitch_busy = true;
        self.twitch_status = "Updating Twitch channel...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();
        let title: String = self.twitch_title.trim().chars().take(140).collect();
        let req = ChannelUpdateRequest {
            title,
            game_id: self.twitch_game_id.clone(),
            broadcaster_language: self.twitch_lang.trim().to_ascii_lowercase(),
            tags: twitch::parse_tags(&self.twitch_tags_input),
        };

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at.clone(), rt.clone()) else {
                let _ = tx.send(TwitchUiEvent::Error("TLS init failed".to_string()));
                return;
            };
            match client.update_channel_info(&uid, &req) {
                Ok(()) => {
                    let (nat, nrt) = client.tokens();
                    if nat != at || nrt != rt {
                        let _ = tx.send(TwitchUiEvent::TokensRefreshed {
                            access_token: nat.to_string(),
                            refresh_token: nrt.to_string(),
                        });
                    }
                    let _ = tx.send(TwitchUiEvent::ChannelUpdated(
                        "Twitch channel updated!".to_string(),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
            }
        });
    }

    fn spawn_search_categories(&mut self) {
        let query = self.twitch_category_query.trim().to_string();
        if self.twitch_busy || !self.is_twitch_signed_in() || query.is_empty() {
            return;
        }
        self.twitch_busy = true;
        self.twitch_status = "Searching categories...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at.clone(), rt.clone()) else {
                let _ = tx.send(TwitchUiEvent::Error("TLS init failed".to_string()));
                return;
            };
            match client.search_categories(&query) {
                Ok(items) => {
                    let (nat, nrt) = client.tokens();
                    if nat != at || nrt != rt {
                        let _ = tx.send(TwitchUiEvent::TokensRefreshed {
                            access_token: nat.to_string(),
                            refresh_token: nrt.to_string(),
                        });
                    }
                    let _ = tx.send(TwitchUiEvent::CategoriesFound(items));
                }
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
            }
        });
    }

    fn spawn_sync_stream_key(&mut self) {
        if self.twitch_busy || !self.is_twitch_signed_in() {
            return;
        }
        self.twitch_busy = true;
        self.twitch_status = "Syncing stream key...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at, rt) else {
                let _ = tx.send(TwitchUiEvent::Error("TLS init failed".to_string()));
                return;
            };
            match client.get_stream_key(&uid) {
                Ok(sk) => {
                    let _ = tx.send(TwitchUiEvent::StreamKeySynced(sk));
                }
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
            }
        });
    }

    fn spawn_create_marker(&mut self) {
        if self.twitch_busy || !self.is_twitch_signed_in() {
            return;
        }
        self.twitch_busy = true;
        self.twitch_status = "Creating VOD marker...".to_string();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at, rt) else {
                let _ = tx.send(TwitchUiEvent::Error("TLS init failed".to_string()));
                return;
            };
            match client.create_stream_marker(&uid, "NulKast Marker") {
                Ok(()) => {
                    let _ = tx.send(TwitchUiEvent::MarkerCreated);
                }
                Err(e) => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
            }
        });
    }

    fn spawn_poll_viewers(&mut self) {
        if !self.is_twitch_signed_in() {
            return;
        }
        self.last_viewer_poll = Instant::now();
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();

        thread::spawn(move || {
            let Ok(mut client) = TwitchClient::new(client_id, at, rt) else {
                return;
            };
            if let Ok(stream_opt) = client.get_live_stream(&uid) {
                let _ = tx.send(TwitchUiEvent::LiveViewerCount(
                    stream_opt.map(|s| s.viewer_count),
                ));
            }
        });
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
                    // Re-enumerate before capturing so stale/closed HWNDs are refreshed automatically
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
                        // Window not open yet — go live immediately on the Vibing standby screen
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
        self.pipeline = Some(StreamPipeline::start(
            self.cfg.clone(),
            target,
            target_label,
            self.stats.clone(),
        ));
    }

    fn stop_stream(&mut self) {
        if let Some(ref p) = self.pipeline {
            p.request_stop();
            if self.stats.state() != StreamState::Error {
                self.stats
                    .set_state(StreamState::Stopping, "Stopping stream...");
            }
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

        // Keep telemetry & audio meters smooth at ~20 Hz while running or awaiting Twitch OAuth
        if self.is_running() || self.twitch_busy || self.twitch_auth_code.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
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
                .min_size(Vec2::new(145.0, 36.0));

                if ui.add_enabled(!stopping, btn).clicked() {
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
                        if let Some(vc) = self.twitch_viewer_count {
                            ui.separator();
                            ui.label(format!("Viewers: {vc}"));
                        }
                    });
                    ui.label(
                        RichText::new(format!(
                            "{}  |  Encoder: {}",
                            self.stats.status_message(),
                            self.stats.encoder_name()
                        ))
                        .size(11.5)
                        .color(Color32::from_rgb(185, 192, 206)),
                    )
                    .on_hover_text(format!(
                        "{}\nLog file: {}",
                        self.stats.status_message(),
                        crate::config::AppConfig::log_path().display()
                    ));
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
                            let display_label = crate::platform::truncate_label(current_label, 62);
                            egui::ComboBox::from_id_salt("capture_source")
                                .width(460.0)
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
                            egui::ComboBox::from_id_salt("ingest_server")
                                .width(380.0)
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
                section_card(ui, "4. Twitch Channel (Title, Category, Tags)", |ui| {
                    if !self.is_twitch_signed_in() {
                        ui.horizontal(|ui| {
                            let btn = egui::Button::new(
                                RichText::new("Sign in with Twitch")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(145, 70, 255));
                            if ui.add_enabled(!self.twitch_busy, btn).clicked() {
                                self.spawn_device_sign_in();
                            }
                            if let Some((ref code, ref uri)) = self.twitch_auth_code {
                                ui.label(
                                    RichText::new(format!("Code: {code}"))
                                        .strong()
                                        .color(Color32::from_rgb(200, 160, 255)),
                                );
                                if ui.button("Copy Code").clicked() {
                                    ctx.copy_text(code.clone());
                                }
                                if ui.button("Open Page").clicked() {
                                    ctx.open_url(egui::OpenUrl::new_tab(uri.clone()));
                                }
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Signed in as @{}", self.cfg.twitch_login))
                                    .strong()
                                    .color(Color32::from_rgb(169, 112, 255)),
                            );
                            if ui
                                .add_enabled(!self.twitch_busy, egui::Button::new("Refresh"))
                                .clicked()
                            {
                                self.spawn_load_channel();
                            }
                            if ui
                                .add_enabled(
                                    !self.twitch_busy,
                                    egui::Button::new("Sync Stream Key"),
                                )
                                .clicked()
                            {
                                self.spawn_sync_stream_key();
                            }
                            if ui.button("Sign Out").clicked() {
                                self.cfg.twitch_access_token.clear();
                                self.cfg.twitch_refresh_token.clear();
                                self.cfg.twitch_user_id.clear();
                                self.cfg.twitch_login.clear();
                                self.twitch_viewer_count = None;
                                self.twitch_category_results.clear();
                                self.twitch_status = "Signed out".to_string();
                                let _ = self.cfg.save();
                            }
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Title:    ");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.twitch_title)
                                    .desired_width(410.0)
                                    .char_limit(140)
                                    .hint_text("Stream title..."),
                            );
                            ui.label(
                                RichText::new(format!("{}/140", self.twitch_title.chars().count()))
                                    .size(11.0)
                                    .color(Color32::from_rgb(165, 172, 188)),
                            );
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Category: ");
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.twitch_category_query)
                                    .desired_width(340.0)
                                    .hint_text("Search game or category..."),
                            );
                            let enter = resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if (ui
                                .add_enabled(!self.twitch_busy, egui::Button::new("Search"))
                                .clicked()
                                || enter)
                                && !self.twitch_category_query.trim().is_empty()
                            {
                                self.spawn_search_categories();
                            }
                            if !self.twitch_game_name.is_empty() {
                                ui.label(
                                    RichText::new(format!("Active: {}", self.twitch_game_name))
                                        .size(11.0)
                                        .color(Color32::from_rgb(165, 172, 188)),
                                );
                            }
                        });

                        if !self.twitch_category_results.is_empty() {
                            ui.add_space(2.0);
                            ui.horizontal_wrapped(|ui| {
                                let results = self.twitch_category_results.clone();
                                for cat in results {
                                    if ui.small_button(&cat.name).clicked() {
                                        self.twitch_game_id = cat.id;
                                        self.twitch_game_name = cat.name.clone();
                                        self.twitch_category_query = cat.name;
                                        self.twitch_category_results.clear();
                                    }
                                }
                            });
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("Tags:     ");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.twitch_tags_input)
                                    .desired_width(340.0)
                                    .hint_text("gaming, scifi, english"),
                            );
                            ui.label("Lang:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.twitch_lang)
                                    .desired_width(40.0)
                                    .char_limit(5),
                            );
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let upd_btn = egui::Button::new(
                                RichText::new("Update Twitch Channel")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(145, 70, 255));
                            if ui.add_enabled(!self.twitch_busy, upd_btn).clicked() {
                                self.spawn_update_channel();
                            }
                            let is_live = state == StreamState::Live;
                            if ui
                                .add_enabled(
                                    is_live && !self.twitch_busy,
                                    egui::Button::new("Add VOD Marker"),
                                )
                                .clicked()
                            {
                                self.spawn_create_marker();
                            }
                        });
                    }

                    if !self.twitch_status.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(&self.twitch_status)
                                .size(11.5)
                                .color(Color32::from_rgb(185, 192, 206)),
                        );
                    }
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
