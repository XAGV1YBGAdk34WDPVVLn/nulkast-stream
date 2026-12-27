//! Twitch OAuth Device Code sign-in + Helix Channel Management Card (Card 4)
//! with centralized background worker + automatic token-refresh persistence.

use super::{NulKastApp, TwitchUiEvent};
use crate::stats::StreamState;
use crate::twitch::{self, ChannelUpdateRequest, TwitchClient};
use eframe::egui::{self, Color32, RichText};
use std::thread;
use std::time::{Duration, Instant};

impl NulKastApp {
    pub(super) fn is_twitch_signed_in(&self) -> bool {
        !self.cfg.twitch_access_token.is_empty() && !self.cfg.twitch_user_id.is_empty()
    }

    pub(super) fn apply_channel_info(&mut self, info: twitch::ChannelInfo) {
        self.twitch_title = info.title;
        self.twitch_game_id = info.game_id;
        self.twitch_game_name = info.game_name.clone();
        self.twitch_category_query = info.game_name;
        self.twitch_tags_input = info.tags.join(", ");
        if !info.broadcaster_language.is_empty() {
            self.twitch_lang = info.broadcaster_language;
        }
    }

    pub(super) fn poll_twitch_events(&mut self, ctx: &egui::Context) {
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

    /// Centralized Helix background task runner.
    /// Automatically checks if `TwitchClient` refreshed expired OAuth tokens on HTTP 401
    /// and emits `TokensRefreshed` so DPAPI-encrypted tokens are ALWAYS persisted.
    fn spawn_twitch_task<F>(&mut self, set_busy: Option<&str>, report_errors: bool, work: F)
    where
        F: FnOnce(&mut TwitchClient, &str) -> anyhow::Result<TwitchUiEvent> + Send + 'static,
    {
        if !self.is_twitch_signed_in() {
            return;
        }
        if let Some(status) = set_busy {
            if self.twitch_busy {
                return;
            }
            self.twitch_busy = true;
            self.twitch_status = status.to_string();
        }
        let tx = self.twitch_tx.clone();
        let client_id = self.cfg.twitch_client_id.clone();
        let at = self.cfg.twitch_access_token.clone();
        let rt = self.cfg.twitch_refresh_token.clone();
        let uid = self.cfg.twitch_user_id.clone();

        thread::spawn(move || {
            let mut client = match TwitchClient::new(client_id, at.clone(), rt.clone()) {
                Ok(c) => c,
                Err(e) => {
                    if report_errors {
                        let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                    }
                    return;
                }
            };
            let res = work(&mut client, &uid);
            let (nat, nrt) = client.tokens();
            if nat != at || nrt != rt {
                let _ = tx.send(TwitchUiEvent::TokensRefreshed {
                    access_token: nat.to_string(),
                    refresh_token: nrt.to_string(),
                });
            }
            match res {
                Ok(ev) => {
                    let _ = tx.send(ev);
                }
                Err(e) if report_errors => {
                    let _ = tx.send(TwitchUiEvent::Error(format!("{e:#}")));
                }
                Err(_) => {}
            }
        });
    }

    pub(super) fn spawn_device_sign_in(&mut self) {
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

    pub(super) fn spawn_load_channel(&mut self) {
        self.spawn_twitch_task(Some("Loading channel info..."), true, |client, uid| {
            Ok(TwitchUiEvent::ChannelLoaded(client.get_channel_info(uid)?))
        });
    }

    fn spawn_update_channel(&mut self) {
        let req = ChannelUpdateRequest {
            title: self.twitch_title.trim().chars().take(140).collect(),
            game_id: self.twitch_game_id.clone(),
            broadcaster_language: self.twitch_lang.trim().to_ascii_lowercase(),
            tags: twitch::parse_tags(&self.twitch_tags_input),
        };
        self.spawn_twitch_task(Some("Updating Twitch channel..."), true, move |client, uid| {
            client.update_channel_info(uid, &req)?;
            Ok(TwitchUiEvent::ChannelUpdated(
                "Twitch channel updated!".to_string(),
            ))
        });
    }

    fn spawn_search_categories(&mut self) {
        let query = self.twitch_category_query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.spawn_twitch_task(Some("Searching categories..."), true, move |client, _| {
            Ok(TwitchUiEvent::CategoriesFound(
                client.search_categories(&query)?,
            ))
        });
    }

    fn spawn_sync_stream_key(&mut self) {
        self.spawn_twitch_task(Some("Syncing stream key..."), true, |client, uid| {
            Ok(TwitchUiEvent::StreamKeySynced(client.get_stream_key(uid)?))
        });
    }

    fn spawn_create_marker(&mut self) {
        self.spawn_twitch_task(Some("Creating VOD marker..."), true, |client, uid| {
            client.create_stream_marker(uid, "NulKast Marker")?;
            Ok(TwitchUiEvent::MarkerCreated)
        });
    }

    pub(super) fn spawn_poll_viewers(&mut self) {
        self.last_viewer_poll = Instant::now();
        self.spawn_twitch_task(None, false, |client, uid| {
            let stream_opt = client.get_live_stream(uid)?;
            Ok(TwitchUiEvent::LiveViewerCount(
                stream_opt.map(|s| s.viewer_count),
            ))
        });
    }

    pub(super) fn draw_twitch_channel_card(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        state: StreamState,
    ) {
        super::section_card(ui, "4. Twitch Channel (Title, Category, Tags)", |ui| {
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
                        .add_enabled(!self.twitch_busy, egui::Button::new("Sync Stream Key"))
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
                    let title_w = (ui.available_width() - 56.0).clamp(200.0, 520.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.twitch_title)
                            .desired_width(title_w)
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
                    let cat_w = if self.twitch_game_name.is_empty() {
                        (ui.available_width() - 72.0).clamp(180.0, 380.0)
                    } else {
                        245.0
                    };
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.twitch_category_query)
                            .desired_width(cat_w)
                            .hint_text("Search game or category..."),
                    );
                    let enter =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui
                        .add_enabled(!self.twitch_busy, egui::Button::new("Search"))
                        .clicked()
                        || enter)
                        && !self.twitch_category_query.trim().is_empty()
                    {
                        self.spawn_search_categories();
                    }
                    if !self.twitch_game_name.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Active: {}", self.twitch_game_name))
                                    .size(11.0)
                                    .color(Color32::from_rgb(165, 172, 188)),
                            )
                            .truncate(),
                        )
                        .on_hover_text(format!("Active Twitch category: {}", self.twitch_game_name));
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
                    let tags_w = (ui.available_width() - 104.0).clamp(180.0, 440.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.twitch_tags_input)
                            .desired_width(tags_w)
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
    }
}
