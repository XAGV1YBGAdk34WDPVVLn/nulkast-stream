use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Idle,
    Connecting,
    Live,
    DryRun,
    Reconnecting,
    Stopping,
    Error,
}

impl StreamState {
    pub fn label(self) -> &'static str {
        match self {
            StreamState::Idle => "IDLE",
            StreamState::Connecting => "CONNECTING...",
            StreamState::Live => "LIVE",
            StreamState::DryRun => "DRY RUN (LOCAL)",
            StreamState::Reconnecting => "RECONNECTING...",
            StreamState::Stopping => "STOPPING...",
            StreamState::Error => "ERROR",
        }
    }
}

/// Lock-free telemetry shared between capture/encode/network threads and the UI.
pub struct StreamStats {
    state: RwLock<StreamState>,
    status_message: RwLock<String>,
    encoder_name: RwLock<String>,
    started_at: RwLock<Option<Instant>>,

    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub bytes_sent: AtomicU64,

    // Fixed-point (value * 10) for atomic floats without locks
    fps_x10: AtomicU32,
    encode_ms_x10: AtomicU32,
    bitrate_kbps: AtomicU32,
    target_bitrate_kbps: AtomicU32,
    game_peak_db_x10: AtomicU32, // stored as (db + 100.0) * 10
    mic_peak_db_x10: AtomicU32,  // stored as (db + 100.0) * 10

    pub game_volume_x100: AtomicU32,
    pub game_muted: AtomicBool,
    pub mic_volume_x100: AtomicU32,
    pub mic_muted: AtomicBool,
    pub mic_gate_db_x10: AtomicU32, // stored as (db + 100.0) * 10
}

impl Default for StreamStats {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl StreamStats {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(StreamState::Idle),
            status_message: RwLock::new("Ready".to_string()),
            encoder_name: RwLock::new("Not initialized".to_string()),
            started_at: RwLock::new(None),
            frames_encoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            fps_x10: AtomicU32::new(0),
            encode_ms_x10: AtomicU32::new(0),
            bitrate_kbps: AtomicU32::new(0),
            target_bitrate_kbps: AtomicU32::new(0),
            game_peak_db_x10: AtomicU32::new(0),
            mic_peak_db_x10: AtomicU32::new(0),
            game_volume_x100: AtomicU32::new(100),
            game_muted: AtomicBool::new(false),
            mic_volume_x100: AtomicU32::new(100),
            mic_muted: AtomicBool::new(false),
            mic_gate_db_x10: AtomicU32::new(500), // -50.0 dB
        }
    }

    pub fn reset_session(&self) {
        self.frames_encoded.store(0, Ordering::Relaxed);
        self.frames_dropped.store(0, Ordering::Relaxed);
        self.bytes_sent.store(0, Ordering::Relaxed);
        self.fps_x10.store(0, Ordering::Relaxed);
        self.encode_ms_x10.store(0, Ordering::Relaxed);
        self.bitrate_kbps.store(0, Ordering::Relaxed);
        self.target_bitrate_kbps.store(0, Ordering::Relaxed);
        *self.started_at.write() = Some(Instant::now());
    }

    pub fn set_state(&self, state: StreamState, msg: impl Into<String>) {
        *self.state.write() = state;
        *self.status_message.write() = msg.into();
        if matches!(state, StreamState::Idle | StreamState::Error) {
            *self.started_at.write() = None;
        }
    }

    pub fn set_status_message(&self, msg: impl Into<String>) {
        *self.status_message.write() = msg.into();
    }

    pub fn state(&self) -> StreamState {
        *self.state.read()
    }

    pub fn status_message(&self) -> String {
        self.status_message.read().clone()
    }

    pub fn set_encoder_name(&self, name: impl Into<String>) {
        *self.encoder_name.write() = name.into();
    }

    pub fn encoder_name(&self) -> String {
        self.encoder_name.read().clone()
    }

    /// Borrow status and encoder strings without cloning intermediate `String`s on every UI repaint.
    pub fn with_status_and_encoder<R>(&self, f: impl FnOnce(&str, &str) -> R) -> R {
        let status = self.status_message.read();
        let encoder = self.encoder_name.read();
        f(&status, &encoder)
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started_at
            .read()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    pub fn set_fps(&self, fps: f32) {
        self.fps_x10
            .store((fps.clamp(0.0, 999.9) * 10.0) as u32, Ordering::Relaxed);
    }

    pub fn fps(&self) -> f32 {
        self.fps_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    pub fn set_encode_ms(&self, ms: f32) {
        self.encode_ms_x10
            .store((ms.clamp(0.0, 999.9) * 10.0) as u32, Ordering::Relaxed);
    }

    pub fn encode_ms(&self) -> f32 {
        self.encode_ms_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    pub fn set_bitrate_kbps(&self, kbps: u32) {
        self.bitrate_kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_target_bitrate_kbps(&self, kbps: u32) {
        self.target_bitrate_kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn set_game_peak_db(&self, db: f32) {
        let encoded = ((db.clamp(-100.0, 0.0) + 100.0) * 10.0) as u32;
        self.game_peak_db_x10.store(encoded, Ordering::Relaxed);
    }

    pub fn game_peak_db(&self) -> f32 {
        (self.game_peak_db_x10.load(Ordering::Relaxed) as f32 / 10.0) - 100.0
    }

    pub fn set_mic_peak_db(&self, db: f32) {
        let encoded = ((db.clamp(-100.0, 0.0) + 100.0) * 10.0) as u32;
        self.mic_peak_db_x10.store(encoded, Ordering::Relaxed);
    }

    pub fn mic_peak_db(&self) -> f32 {
        (self.mic_peak_db_x10.load(Ordering::Relaxed) as f32 / 10.0) - 100.0
    }

    pub fn sync_audio_controls(
        &self,
        game_vol: f32,
        game_muted: bool,
        mic_vol: f32,
        mic_muted: bool,
        mic_gate_db: f32,
    ) {
        self.game_volume_x100
            .store((game_vol.clamp(0.0, 2.0) * 100.0) as u32, Ordering::Relaxed);
        self.game_muted.store(game_muted, Ordering::Relaxed);
        self.mic_volume_x100
            .store((mic_vol.clamp(0.0, 2.0) * 100.0) as u32, Ordering::Relaxed);
        self.mic_muted.store(mic_muted, Ordering::Relaxed);
        let gate = ((mic_gate_db.clamp(-100.0, 0.0) + 100.0) * 10.0) as u32;
        self.mic_gate_db_x10.store(gate, Ordering::Relaxed);
    }
}
