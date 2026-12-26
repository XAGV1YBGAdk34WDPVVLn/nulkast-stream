use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoPreset {
    P1080Fps60,
    P936Fps60,
    P1080Fps30,
    P720Fps60,
    P720Fps30,
}

impl VideoPreset {
    pub const ALL: [VideoPreset; 5] = [
        VideoPreset::P1080Fps60,
        VideoPreset::P936Fps60,
        VideoPreset::P1080Fps30,
        VideoPreset::P720Fps60,
        VideoPreset::P720Fps30,
    ];

    pub fn label(self) -> &'static str {
        match self {
            VideoPreset::P1080Fps60 => "1080p 60 FPS (7500 kbps — Twitch High)",
            VideoPreset::P936Fps60 => "936p 60 FPS (7500 kbps — Twitch Sharpest Motion)",
            VideoPreset::P1080Fps30 => "1080p 30 FPS (4500 kbps)",
            VideoPreset::P720Fps60 => "720p 60 FPS (4500 kbps — Fast Motion)",
            VideoPreset::P720Fps30 => "720p 30 FPS (3000 kbps — Low Bandwidth)",
        }
    }

    pub fn dimensions(self) -> (u32, u32) {
        match self {
            VideoPreset::P1080Fps60 | VideoPreset::P1080Fps30 => (1920, 1080),
            VideoPreset::P936Fps60 => (1664, 936),
            VideoPreset::P720Fps60 | VideoPreset::P720Fps30 => (1280, 720),
        }
    }

    pub fn fps(self) -> u32 {
        match self {
            VideoPreset::P1080Fps60 | VideoPreset::P936Fps60 | VideoPreset::P720Fps60 => 60,
            VideoPreset::P1080Fps30 | VideoPreset::P720Fps30 => 30,
        }
    }

    pub fn default_bitrate_kbps(self) -> u32 {
        match self {
            VideoPreset::P1080Fps60 | VideoPreset::P936Fps60 => 7500,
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

pub const DEFAULT_TWITCH_CLIENT_ID: &str = "kthmjkw8kjneophomv5rtrm5pjfd7f";

fn default_twitch_client_id() -> String {
    DEFAULT_TWITCH_CLIENT_ID.to_string()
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
    #[serde(default = "default_twitch_client_id")]
    pub twitch_client_id: String,
    #[serde(default)]
    pub twitch_access_token: String,
    #[serde(default)]
    pub twitch_refresh_token: String,
    #[serde(default)]
    pub twitch_user_id: String,
    #[serde(default)]
    pub twitch_login: String,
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
            twitch_client_id: default_twitch_client_id(),
            twitch_access_token: String::new(),
            twitch_refresh_token: String::new(),
            twitch_user_id: String::new(),
            twitch_login: String::new(),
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

    pub fn log_path() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("NulKast").join("nulkast.log")
        } else if let Ok(home) = std::env::var("HOME") {
            PathBuf::from(home).join(".config").join("nulkast").join("nulkast.log")
        } else {
            PathBuf::from("nulkast.log")
        }
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = toml::from_str::<AppConfig>(&text) {
                cfg.stream_key = unprotect_secret(&cfg.stream_key);
                cfg.twitch_access_token = unprotect_secret(&cfg.twitch_access_token);
                cfg.twitch_refresh_token = unprotect_secret(&cfg.twitch_refresh_token);
                if cfg.twitch_client_id.trim().is_empty() {
                    cfg.twitch_client_id = default_twitch_client_id();
                }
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
        let mut to_save = self.clone();
        to_save.stream_key = protect_secret(&self.stream_key);
        to_save.twitch_access_token = protect_secret(&self.twitch_access_token);
        to_save.twitch_refresh_token = protect_secret(&self.twitch_refresh_token);
        let text = toml::to_string_pretty(&to_save)?;
        std::fs::write(path, text)?;
        Ok(())
    }
}

const DPAPI_PREFIX: &str = "dpapi:";

fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(data.len() * 2);
    for &b in data {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = val(pair[0])?;
        let lo = val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

#[cfg(windows)]
fn protect_secret(plain: &str) -> String {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    if plain.is_empty() {
        return String::new();
    }

    let in_bytes = plain.as_bytes();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: in_bytes.len() as u32,
        pbData: in_bytes.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    let res = unsafe {
        CryptProtectData(
            &in_blob,
            windows::core::w!("NulKast Secret"),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if res.is_ok() && !out_blob.pbData.is_null() && out_blob.cbData > 0 {
        let protected =
            unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let encoded = format!("{DPAPI_PREFIX}{}", hex_encode(protected));
        unsafe {
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        }
        encoded
    } else {
        tracing::warn!("DPAPI CryptProtectData failed; storing secret without encryption");
        plain.to_string()
    }
}

#[cfg(windows)]
fn unprotect_secret(stored: &str) -> String {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let Some(hex_part) = stored.strip_prefix(DPAPI_PREFIX) else {
        // Backward-compatible: plaintext value from older config
        return stored.to_string();
    };
    let Some(cipher) = hex_decode(hex_part) else {
        tracing::warn!("Failed to decode DPAPI hex payload");
        return String::new();
    };
    if cipher.is_empty() {
        return String::new();
    }

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    let res = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if res.is_ok() && !out_blob.pbData.is_null() {
        let plain_bytes =
            unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let plain = String::from_utf8_lossy(plain_bytes).into_owned();
        unsafe {
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        }
        plain
    } else {
        tracing::warn!("DPAPI CryptUnprotectData failed for saved secret");
        String::new()
    }
}

#[cfg(not(windows))]
fn protect_secret(plain: &str) -> String {
    let _ = DPAPI_PREFIX;
    plain.to_string()
}

#[cfg(not(windows))]
fn unprotect_secret(stored: &str) -> String {
    stored.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_invalid_inputs() {
        let data = [0x00u8, 0x01, 0x0A, 0x7F, 0x80, 0xFE, 0xFF];
        let enc = hex_encode(&data);
        assert_eq!(enc, "00010a7f80feff");
        assert_eq!(hex_decode(&enc).as_deref(), Some(&data[..]));
        assert_eq!(hex_decode("00010A7F80FEFF").as_deref(), Some(&data[..]));
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn config_toml_roundtrip() {
        let mut cfg = AppConfig::default();
        cfg.stream_key = "live_12345_secret".to_string();
        cfg.video_bitrate_kbps = 5500;
        let toml_str = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: AppConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed.stream_key, "live_12345_secret");
        assert_eq!(parsed.video_bitrate_kbps, 5500);
        assert_eq!(parsed.ingest_url, cfg.ingest_url);
    }

    #[test]
    fn old_config_without_twitch_fields_loads_defaults() {
        let legacy = r#"
ingest_url = "rtmps://ingest.global-contribute.live-video.net:443/app"
stream_key = "dpapi:abcd"
preset = "P1080Fps60"
video_bitrate_kbps = 6000
audio_bitrate_kbps = 160
audio_mode = "DesktopAudio"
game_volume = 1.0
game_muted = false
mic_enabled = true
mic_volume = 1.0
mic_muted = false
mic_noise_gate_db = -50.0
dry_run_local_test = false
"#;
        let parsed: AppConfig = toml::from_str(legacy).expect("parse legacy config");
        assert_eq!(parsed.twitch_client_id, DEFAULT_TWITCH_CLIENT_ID);
        assert!(parsed.twitch_access_token.is_empty());
        assert!(parsed.twitch_login.is_empty());
    }
}
