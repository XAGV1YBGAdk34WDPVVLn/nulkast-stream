use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoPreset {
    P1080Fps60,
    P1080Fps30,
    P720Fps60,
    P720Fps30,
}

impl VideoPreset {
    pub const ALL: [VideoPreset; 4] = [
        VideoPreset::P1080Fps60,
        VideoPreset::P1080Fps30,
        VideoPreset::P720Fps60,
        VideoPreset::P720Fps30,
    ];

    pub fn label(self) -> &'static str {
        match self {
            VideoPreset::P1080Fps60 => "1080p 60 FPS (6000 kbps — Twitch Max)",
            VideoPreset::P1080Fps30 => "1080p 30 FPS (4500 kbps)",
            VideoPreset::P720Fps60 => "720p 60 FPS (4500 kbps — Fast Motion)",
            VideoPreset::P720Fps30 => "720p 30 FPS (3000 kbps — Low Bandwidth)",
        }
    }

    pub fn dimensions(self) -> (u32, u32) {
        match self {
            VideoPreset::P1080Fps60 | VideoPreset::P1080Fps30 => (1920, 1080),
            VideoPreset::P720Fps60 | VideoPreset::P720Fps30 => (1280, 720),
        }
    }

    pub fn fps(self) -> u32 {
        match self {
            VideoPreset::P1080Fps60 | VideoPreset::P720Fps60 => 60,
            VideoPreset::P1080Fps30 | VideoPreset::P720Fps30 => 30,
        }
    }

    pub fn default_bitrate_kbps(self) -> u32 {
        match self {
            VideoPreset::P1080Fps60 => 6000,
            VideoPreset::P1080Fps30 => 4500,
            VideoPreset::P720Fps60 => 4500,
            VideoPreset::P720Fps30 => 3000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestServer {
    pub name: &'static str,
    pub url: &'static str,
}

pub const TWITCH_INGEST_SERVERS: &[IngestServer] = &[
    IngestServer {
        name: "Twitch Global Auto (RTMPS — Recommended)",
        url: "rtmps://ingest.global-contribute.live-video.net:443/app",
    },
    IngestServer {
        name: "Twitch Global Auto (RTMP)",
        url: "rtmp://ingest.global-contribute.live-video.net:1935/app",
    },
    IngestServer {
        name: "US East: Ashburn, VA (RTMPS)",
        url: "rtmps://iad05.contribute.live-video.net:443/app",
    },
    IngestServer {
        name: "US Central: Chicago, IL (RTMPS)",
        url: "rtmps://ord02.contribute.live-video.net:443/app",
    },
    IngestServer {
        name: "US West: Los Angeles, CA (RTMPS)",
        url: "rtmps://lax02.contribute.live-video.net:443/app",
    },
    IngestServer {
        name: "EU Central: Frankfurt, DE (RTMPS)",
        url: "rtmps://fra05.contribute.live-video.net:443/app",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureMode {
    #[serde(alias = "GameWindowOnly", alias = "AllDesktopAudio")]
    DesktopAudio,
    Disabled,
}

impl AudioCaptureMode {
    pub fn label(self) -> &'static str {
        match self {
            AudioCaptureMode::DesktopAudio => "Desktop / Game Audio (WASAPI Loopback)",
            AudioCaptureMode::Disabled => "Disabled (Video + Mic Only)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub ingest_url: String,
    pub stream_key: String,
    pub preset: VideoPreset,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub audio_mode: AudioCaptureMode,
    pub game_volume: f32,
    pub game_muted: bool,
    pub mic_enabled: bool,
    pub mic_volume: f32,
    pub mic_muted: bool,
    pub mic_noise_gate_db: f32,
    pub dry_run_local_test: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        let preset = VideoPreset::P1080Fps60;
        Self {
            ingest_url: TWITCH_INGEST_SERVERS[0].url.to_string(),
            stream_key: String::new(),
            preset,
            video_bitrate_kbps: preset.default_bitrate_kbps(),
            audio_bitrate_kbps: 160,
            audio_mode: AudioCaptureMode::DesktopAudio,
            game_volume: 1.0,
            game_muted: false,
            mic_enabled: true,
            mic_volume: 1.0,
            mic_muted: false,
            mic_noise_gate_db: -50.0,
            dry_run_local_test: false,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("NulKast").join("config.toml")
        } else if let Ok(home) = std::env::var("HOME") {
            PathBuf::from(home).join(".config").join("nulkast").join("config.toml")
        } else {
            PathBuf::from("nulkast.toml")
        }
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str(&text) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        std::fs::write(path, text)?;
        Ok(())
    }
}
