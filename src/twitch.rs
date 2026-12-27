//! Twitch OAuth Device Code Grant + Helix API client (zero backend needed).

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

pub const TWITCH_SCOPES: &str = "channel:manage:broadcast channel:read:stream_key";
const OAUTH_DEVICE_URL: &str = "https://id.twitch.tv/oauth2/device";
const OAUTH_TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
const HELIX_BASE: &str = "https://api.twitch.tv/helix";

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAuthStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[allow(dead_code)]
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub expires_in: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TwitchUser {
    pub id: String,
    pub login: String,
    #[allow(dead_code)]
    pub display_name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelInfo {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub game_id: String,
    #[serde(default)]
    pub game_name: String,
    #[serde(default)]
    pub broadcaster_language: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CategoryItem {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LiveStreamInfo {
    pub viewer_count: u64,
    #[allow(dead_code)]
    #[serde(default)]
    pub title: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub game_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelUpdateRequest {
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub game_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub broadcaster_language: String,
    pub tags: Vec<String>,
}

/// Percent-encode a string for URL query parameters.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Sanitize a comma-separated tag input into up to 10 valid Twitch tags
/// (alphanumeric only, max 25 chars each, case-insensitive deduplicated).
pub fn parse_tags(input: &str) -> Vec<String> {
    let mut seen = Vec::<String>::new();
    let mut out = Vec::<String>::new();

    for raw in input.split(',') {
        let cleaned: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(25)
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.push(lower);
        out.push(cleaned);
        if out.len() >= 10 {
            break;
        }
    }
    out
}

fn build_agent() -> Result<ureq::Agent> {
    let tls = Arc::new(native_tls::TlsConnector::new().context("Failed to init TLS connector")?);
    Ok(ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(12))
        .tls_connector(tls)
        .build())
}

pub fn start_device_auth(client_id: &str) -> Result<DeviceAuthStart> {
    let agent = build_agent()?;
    let resp = agent
        .post(OAUTH_DEVICE_URL)
        .send_form(&[("client_id", client_id), ("scopes", TWITCH_SCOPES)]);

    match resp {
        Ok(r) => {
            let parsed = r
                .into_json::<DeviceAuthStart>()
                .context("Failed to parse Twitch device auth response")?;
            tracing::info!(
                "Twitch OAuth device auth started (user_code={})",
                parsed.user_code
            );
            Ok(parsed)
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            bail!("Twitch device auth failed (HTTP {code}): {body}");
        }
        Err(e) => Err(anyhow!("Twitch device auth request failed: {e}")),
    }
}

/// Poll Twitch OAuth token endpoint once.
/// Returns `Ok(None)` while authorization is still pending.
pub fn poll_device_token(client_id: &str, device_code: &str) -> Result<Option<OAuthTokens>> {
    let agent = build_agent()?;
    let resp = agent.post(OAUTH_TOKEN_URL).send_form(&[
        ("client_id", client_id),
        ("scopes", TWITCH_SCOPES),
        ("device_code", device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ]);

    match resp {
        Ok(r) => {
            let tokens = r
                .into_json::<OAuthTokens>()
                .context("Failed to parse Twitch token response")?;
            Ok(Some(tokens))
        }
        Err(ureq::Error::Status(400, r)) => {
            let body = r.into_string().unwrap_or_default();
            if body.contains("authorization_pending") || body.contains("slow_down") {
                Ok(None)
            } else {
                bail!("Twitch authorization failed: {body}");
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            bail!("Twitch token poll failed (HTTP {code}): {body}");
        }
        Err(e) => Err(anyhow!("Twitch token poll error: {e}")),
    }
}

pub fn refresh_tokens(client_id: &str, refresh_token: &str) -> Result<OAuthTokens> {
    if refresh_token.trim().is_empty() {
        bail!("No refresh token available; please sign in to Twitch again");
    }
    let agent = build_agent()?;
    let resp = agent.post(OAUTH_TOKEN_URL).send_form(&[
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ]);

    match resp {
        Ok(r) => r
            .into_json::<OAuthTokens>()
            .context("Failed to parse Twitch refresh response"),
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            bail!("Twitch token refresh failed (HTTP {code}): {body}");
        }
        Err(e) => Err(anyhow!("Twitch token refresh error: {e}")),
    }
}

#[derive(Deserialize)]
struct HelixList<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct StreamKeyData {
    stream_key: String,
}

pub struct TwitchClient {
    agent: ureq::Agent,
    client_id: String,
    access_token: String,
    refresh_token: String,
}

impl TwitchClient {
    pub fn new(client_id: String, access_token: String, refresh_token: String) -> Result<Self> {
        Ok(Self {
            agent: build_agent()?,
            client_id,
            access_token,
            refresh_token,
        })
    }

    pub fn tokens(&self) -> (&str, &str) {
        (&self.access_token, &self.refresh_token)
    }

    fn try_refresh(&mut self) -> Result<()> {
        tracing::info!("Twitch OAuth access token expired (HTTP 401); refreshing token...");
        let new_tokens = refresh_tokens(&self.client_id, &self.refresh_token)?;
        self.access_token = new_tokens.access_token;
        if !new_tokens.refresh_token.is_empty() {
            self.refresh_token = new_tokens.refresh_token;
        }
        tracing::info!("Twitch OAuth access token refreshed successfully");
        Ok(())
    }

    fn request_json<T: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        for attempt in 0..2 {
            let req = self
                .agent
                .request(method, url)
                .set("Client-Id", &self.client_id)
                .set("Authorization", &format!("Bearer {}", self.access_token));
            let resp = match body {
                Some(b) => req.send_json(b.clone()),
                None => req.call(),
            };
            match resp {
                Ok(r) => return r.into_json::<T>().context("Invalid JSON from Twitch Helix"),
                Err(ureq::Error::Status(401, _)) if attempt == 0 && !self.refresh_token.is_empty() => {
                    self.try_refresh()?;
                    continue;
                }
                Err(ureq::Error::Status(code, r)) => {
                    let msg = r.into_string().unwrap_or_default();
                    bail!("Twitch API error (HTTP {code}): {msg}");
                }
                Err(e) => return Err(anyhow!("Twitch API request failed: {e}")),
            }
        }
        bail!("Twitch API request failed after token refresh")
    }

    fn request_empty(
        &mut self,
        method: &str,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<()> {
        for attempt in 0..2 {
            let req = self
                .agent
                .request(method, url)
                .set("Client-Id", &self.client_id)
                .set("Authorization", &format!("Bearer {}", self.access_token));
            let resp = match body {
                Some(b) => req.send_json(b.clone()),
                None => req.call(),
            };
            match resp {
                Ok(_) => return Ok(()),
                Err(ureq::Error::Status(401, _)) if attempt == 0 && !self.refresh_token.is_empty() => {
                    self.try_refresh()?;
                    continue;
                }
                Err(ureq::Error::Status(code, r)) => {
                    let msg = r.into_string().unwrap_or_default();
                    bail!("Twitch API error (HTTP {code}): {msg}");
                }
                Err(e) => return Err(anyhow!("Twitch API request failed: {e}")),
            }
        }
        bail!("Twitch API request failed after token refresh")
    }

    pub fn get_current_user(&mut self) -> Result<TwitchUser> {
        let res: HelixList<TwitchUser> =
            self.request_json("GET", &format!("{HELIX_BASE}/users"), None)?;
        res.data
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Twitch returned no user for this token"))
    }

    pub fn get_channel_info(&mut self, broadcaster_id: &str) -> Result<ChannelInfo> {
        let url = format!("{HELIX_BASE}/channels?broadcaster_id={}", url_encode(broadcaster_id));
        let res: HelixList<ChannelInfo> = self.request_json("GET", &url, None)?;
        res.data
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Twitch returned no channel info"))
    }

    pub fn update_channel_info(
        &mut self,
        broadcaster_id: &str,
        req: &ChannelUpdateRequest,
    ) -> Result<()> {
        let url = format!("{HELIX_BASE}/channels?broadcaster_id={}", url_encode(broadcaster_id));
        let payload = serde_json::to_value(req)?;
        self.request_empty("PATCH", &url, Some(&payload))?;
        tracing::info!(
            "Twitch Helix PATCH /channels succeeded: broadcaster_id={broadcaster_id}, title_len={}, game_id='{}', tags={}, lang='{}'",
            req.title.len(),
            req.game_id,
            req.tags.len(),
            req.broadcaster_language
        );
        Ok(())
    }

    pub fn search_categories(&mut self, query: &str) -> Result<Vec<CategoryItem>> {
        let url = format!(
            "{HELIX_BASE}/search/categories?query={}&first=10",
            url_encode(query)
        );
        let res: HelixList<CategoryItem> = self.request_json("GET", &url, None)?;
        Ok(res.data)
    }

    pub fn get_stream_key(&mut self, broadcaster_id: &str) -> Result<String> {
        let url = format!(
            "{HELIX_BASE}/streams/key?broadcaster_id={}",
            url_encode(broadcaster_id)
        );
        let res: HelixList<StreamKeyData> = self.request_json("GET", &url, None)?;
        res.data
            .into_iter()
            .next()
            .map(|d| d.stream_key)
            .ok_or_else(|| anyhow!("Twitch returned no stream key"))
    }

    pub fn get_live_stream(&mut self, user_id: &str) -> Result<Option<LiveStreamInfo>> {
        let url = format!("{HELIX_BASE}/streams?user_id={}", url_encode(user_id));
        let res: HelixList<LiveStreamInfo> = self.request_json("GET", &url, None)?;
        Ok(res.data.into_iter().next())
    }

    pub fn create_stream_marker(&mut self, user_id: &str, description: &str) -> Result<()> {
        let url = format!("{HELIX_BASE}/streams/markers");
        let desc: String = description.chars().take(140).collect();
        let payload = serde_json::json!({
            "user_id": user_id,
            "description": desc,
        });
        self.request_empty("POST", &url, Some(&payload))?;
        tracing::info!(
            "Twitch Helix POST /streams/markers succeeded: user_id={user_id}, desc='{desc}'"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encodes_query_strings() {
        assert_eq!(url_encode("Retro Sci-Fi RPG"), "Retro%20Sci-Fi%20RPG");
        assert_eq!(url_encode("a-b_c.d~1"), "a-b_c.d~1");
        assert_eq!(url_encode("C++ & Rust"), "C%2B%2B%20%26%20Rust");
    }

    #[test]
    fn parses_and_sanitizes_twitch_tags() {
        let tags = parse_tags(" Gaming, retro-rpg, GAMING, English!,  , one two, a, b, c, d, e, f, g ");
        assert_eq!(tags.len(), 10);
        assert_eq!(tags[0], "Gaming");
        assert_eq!(tags[1], "retrorpg");
        assert_eq!(tags[2], "English");
        assert_eq!(tags[3], "onetwo");

        let long_tag = "x".repeat(40);
        assert_eq!(parse_tags(&long_tag)[0].len(), 25);
    }

    #[test]
    fn deserializes_helix_channel_info() {
        let json = r#"{
            "data": [{
                "title": "Live Game Dev Stream!",
                "game_id": "12345",
                "game_name": "Retro Sci-Fi RPG",
                "broadcaster_language": "en",
                "tags": ["SciFi", "MMORPG"]
            }]
        }"#;
        let parsed: HelixList<ChannelInfo> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.data[0].title, "Live Game Dev Stream!");
        assert_eq!(parsed.data[0].game_name, "Retro Sci-Fi RPG");
        assert_eq!(parsed.data[0].tags, vec!["SciFi", "MMORPG"]);
    }
}
