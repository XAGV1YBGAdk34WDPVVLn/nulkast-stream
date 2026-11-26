#[cfg(windows)]
use crate::config::AudioCaptureMode;
use crate::config::AppConfig;
use crate::platform::CaptureTarget;
use crate::protocol::flv;
use crate::protocol::rtmp::RtmpPublisher;
use crate::stats::{StreamState, StreamStats};
use crossbeam_channel::{bounded, Receiver};
#[cfg(windows)]
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Debug)]
enum OutPacket {
    VideoSeqHeader(Vec<u8>),
    AudioSeqHeader(Vec<u8>),
    VideoFrame {
        tag: Vec<u8>,
        ts_ms: u32,
        is_keyframe: bool,
    },
    AudioFrame {
        tag: Vec<u8>,
        ts_ms: u32,
    },
}

pub struct StreamPipeline {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl StreamPipeline {
    pub fn start(
        cfg: AppConfig,
        target: CaptureTarget,
        stats: Arc<StreamStats>,
    ) -> Self {
        stats.reset_session();
        let stop = Arc::new(AtomicBool::new(false));
        let (pkt_tx, pkt_rx) = bounded::<OutPacket>(120);
        // Single shared monotonic clock for sample-accurate A/V sync (0 ms lip-sync drift)
        let session_epoch = Instant::now();

        let mut handles = Vec::new();

        // 1. Network / Dry-Run Sink Thread
        {
            let stop = stop.clone();
            let stats = stats.clone();
            let cfg = cfg.clone();
            handles.push(thread::spawn(move || {
                run_network_loop(cfg, pkt_rx, stop, stats);
            }));
        }

        // 2. Video + Audio Capture/Encode Threads (Windows native GPU + WASAPI)
        #[cfg(windows)]
        {
            let stop_v = stop.clone();
            let stats_v = stats.clone();
            let cfg_v = cfg.clone();
            let tx_v = pkt_tx.clone();
            handles.push(thread::spawn(move || {
                if let Err(e) = run_windows_video_loop(
                    cfg_v,
                    target,
                    session_epoch,
                    tx_v,
                    stop_v.clone(),
                    stats_v.clone(),
                ) {
                    tracing::error!("Video pipeline error: {e:#}");
                    stats_v.set_state(StreamState::Error, format!("Video error: {e}"));
                    stop_v.store(true, Ordering::Relaxed);
                }
            }));

            let stop_a = stop.clone();
            let stats_a = stats.clone();
            let cfg_a = cfg.clone();
            let tx_a = pkt_tx;
            handles.push(thread::spawn(move || {
                if let Err(e) =
                    run_windows_audio_loop(cfg_a, session_epoch, tx_a, stop_a, stats_a)
                {
                    tracing::warn!("Audio pipeline stopped: {e:#}");
                }
            }));
        }

        #[cfg(not(windows))]
        {
            let _ = (target, pkt_tx, session_epoch);
            stats.set_state(
                StreamState::Error,
                "Windows GPU capture requires running nulkast.exe on Windows 10/11",
            );
            stop.store(true, Ordering::Relaxed);
        }

        Self { stop, handles }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn stop(mut self, stats: &StreamStats) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        if stats.state() != StreamState::Error {
            stats.set_state(StreamState::Idle, "Stopped");
        }
    }
}

/// Hybrid sleep + sub-millisecond spin for rock-solid 60.00 FPS pacing on Windows
/// without wasting CPU (sleeps for bulk of interval, spins only final 1.5 ms).
#[cfg(windows)]
fn sleep_until_precise(deadline: Instant, stop: &AtomicBool) {
    const SPIN_MARGIN: Duration = Duration::from_micros(1_500);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        if remaining > SPIN_MARGIN {
            thread::sleep(remaining - SPIN_MARGIN);
        } else {
            std::hint::spin_loop();
        }
    }
}

fn run_network_loop(
    cfg: AppConfig,
    rx: Receiver<OutPacket>,
    stop: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
) {
    let (width, height) = cfg.preset.dimensions();
    let fps = cfg.preset.fps();

    if cfg.dry_run_local_test {
        stats.set_state(
            StreamState::DryRun,
            format!("Local GPU benchmark ({width}x{height} @ {fps}fps, no upload)"),
        );
        let mut window_start = Instant::now();
        let mut window_bytes: u64 = 0;

        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(pkt) => {
                    let len = match &pkt {
                        OutPacket::VideoSeqHeader(b) | OutPacket::AudioSeqHeader(b) => b.len(),
                        OutPacket::VideoFrame { tag, .. } | OutPacket::AudioFrame { tag, .. } => {
                            tag.len()
                        }
                    } as u64;
                    window_bytes += len;
                    stats.bytes_sent.fetch_add(len, Ordering::Relaxed);
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }

            let elapsed = window_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let kbps = ((window_bytes as f64 * 8.0) / elapsed / 1000.0) as u32;
                stats.set_bitrate_kbps(kbps);
                window_bytes = 0;
                window_start = Instant::now();
            }
        }
        return;
    }

    let mut cached_video_hdr: Option<Vec<u8>> = None;
    let mut cached_audio_hdr: Option<Vec<u8>> = Some(flv::build_aac_sequence_header_48k_stereo());
    let mut backoff_secs = 1u64;

    while !stop.load(Ordering::Relaxed) {
        stats.set_state(
            StreamState::Connecting,
            format!("Connecting to {}...", cfg.ingest_url),
        );

        let mut publisher = match RtmpPublisher::connect_and_publish(
            &cfg.ingest_url,
            &cfg.stream_key,
            width,
            height,
            fps,
            cfg.video_bitrate_kbps,
            cfg.audio_bitrate_kbps,
        ) {
            Ok(p) => {
                backoff_secs = 1;
                stats.set_state(StreamState::Live, "Streaming live to Twitch (RTMPS)");
                p
            }
            Err(e) => {
                tracing::error!("RTMP connect failed: {e:#}");
                stats.set_state(
                    StreamState::Reconnecting,
                    format!("Connect failed ({e}); retrying in {backoff_secs}s..."),
                );
                for _ in 0..(backoff_secs * 10) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                backoff_secs = (backoff_secs * 2).min(8);
                continue;
            }
        };

        // Re-send sequence headers if already known (critical on reconnect)
        let mut sent_video_hdr = false;
        // Gate on IDR keyframe after connect/reconnect so Twitch never decodes broken P-frames
        let mut awaiting_keyframe = true;
        let mut last_video_ts: u32 = 0;
        let mut last_audio_ts: u32 = 0;

        if let Some(ref vhdr) = cached_video_hdr {
            if publisher.send_video(vhdr.clone(), 0, false).is_ok() {
                sent_video_hdr = true;
            }
        }
        if let Some(ref ahdr) = cached_audio_hdr {
            let _ = publisher.send_audio(ahdr.clone(), 0);
        }

        let mut window_start = Instant::now();
        let mut last_poll = Instant::now();
        let mut window_bytes: u64 = 0;

        while !stop.load(Ordering::Relaxed) {
            if last_poll.elapsed() >= Duration::from_millis(250) {
                last_poll = Instant::now();
                if let Err(e) = publisher.poll_server() {
                    tracing::warn!("RTMP server poll error, reconnecting: {e:#}");
                    stats.set_state(
                        StreamState::Reconnecting,
                        format!("Server disconnected ({e}), reconnecting..."),
                    );
                    break;
                }
            }

            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(pkt) => {
                    let send_res = match pkt {
                        OutPacket::VideoSeqHeader(hdr) => {
                            cached_video_hdr = Some(hdr.clone());
                            sent_video_hdr = true;
                            publisher.send_video(hdr, 0, false)
                        }
                        OutPacket::AudioSeqHeader(hdr) => {
                            cached_audio_hdr = Some(hdr.clone());
                            publisher.send_audio(hdr, 0)
                        }
                        OutPacket::VideoFrame {
                            tag,
                            ts_ms,
                            is_keyframe,
                        } => {
                            if !sent_video_hdr {
                                continue;
                            }
                            if awaiting_keyframe {
                                if !is_keyframe {
                                    continue;
                                }
                                awaiting_keyframe = false;
                            }
                            let mono_ts = ts_ms.max(last_video_ts);
                            last_video_ts = mono_ts;
                            publisher.send_video(tag, mono_ts, !is_keyframe)
                        }
                        OutPacket::AudioFrame { tag, ts_ms } => {
                            let mono_ts = ts_ms.max(last_audio_ts);
                            last_audio_ts = mono_ts;
                            publisher.send_audio(tag, mono_ts)
                        }
                    };

                    match send_res {
                        Ok(n) => {
                            window_bytes += n as u64;
                            stats.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(e) => {
                            tracing::warn!("RTMP send error, reconnecting: {e:#}");
                            stats.set_state(
                                StreamState::Reconnecting,
                                format!("Connection dropped ({e}), reconnecting..."),
                            );
                            break;
                        }
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            }

            let elapsed = window_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let kbps = ((window_bytes as f64 * 8.0) / elapsed / 1000.0) as u32;
                stats.set_bitrate_kbps(kbps);
                window_bytes = 0;
                window_start = Instant::now();
            }
        }
    }
}

#[cfg(windows)]
fn run_windows_video_loop(
    cfg: AppConfig,
    target: CaptureTarget,
    session_epoch: Instant,
    tx: Sender<OutPacket>,
    stop: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
) -> anyhow::Result<()> {
    use crate::platform::windows::capture_wgc::WgcGpuCapture;
    use crate::platform::windows::encoder_h264::HardwareH264Encoder;
    use windows::Win32::Media::MediaFoundation::{
        MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
    };
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
    }

    let (width, height) = cfg.preset.dimensions();
    let fps = cfg.preset.fps();
    let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);

    let result = (|| -> anyhow::Result<()> {
        let mut capture = WgcGpuCapture::new(&target, width, height)?;
        let mut encoder = HardwareH264Encoder::new(
            &capture.d3d_device,
            width,
            height,
            fps,
            cfg.video_bitrate_kbps,
        )?;
        stats.set_encoder_name(&encoder.friendly_name);

        let mut next_tick = Instant::now();
        let mut sent_sps_pps = false;

        let mut fps_window_start = Instant::now();
        let mut fps_window_frames = 0u32;

        while !stop.load(Ordering::Relaxed) {
            sleep_until_precise(next_tick, &stop);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            next_tick += frame_interval;
            if Instant::now() > next_tick + frame_interval * 4 {
                next_tick = Instant::now() + frame_interval;
            }

            let t0 = Instant::now();
            let Some(nv12_tex) = capture.acquire_nv12_texture()? else {
                continue;
            };

            let ts_ms = session_epoch.elapsed().as_millis() as u64;
            let encoded = encoder.encode_texture(nv12_tex, ts_ms)?;
            let encode_ms = t0.elapsed().as_secs_f32() * 1000.0;
            stats.set_encode_ms(encode_ms);

            for (annex_b, pkt_ts_ms) in encoded {
                if !sent_sps_pps {
                    if let Some((sps, pps)) = flv::extract_sps_pps(&annex_b) {
                        if let Some(hdr) = flv::build_avc_sequence_header(&sps, &pps) {
                            let _ = tx.send(OutPacket::VideoSeqHeader(hdr));
                            sent_sps_pps = true;
                        }
                    }
                }

                if let Some((tag, is_keyframe)) = flv::build_avc_nalu_tag(&annex_b, 0) {
                    let pkt = OutPacket::VideoFrame {
                        tag,
                        ts_ms: pkt_ts_ms,
                        is_keyframe,
                    };
                    if tx.try_send(pkt).is_err() {
                        stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                        fps_window_frames += 1;
                    }
                }
            }

            let fps_elapsed = fps_window_start.elapsed().as_secs_f32();
            if fps_elapsed >= 1.0 {
                stats.set_fps(fps_window_frames as f32 / fps_elapsed);
                fps_window_frames = 0;
                fps_window_start = Instant::now();
            }
        }
        Ok(())
    })();

    unsafe {
        let _ = MFShutdown();
        RoUninitialize();
    }
    result
}

#[cfg(windows)]
fn run_windows_audio_loop(
    cfg: AppConfig,
    session_epoch: Instant,
    tx: Sender<OutPacket>,
    stop: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
) -> anyhow::Result<()> {
    use crate::audio::mixer::{AudioMixer, AAC_FRAME_SAMPLES};
    use crate::platform::windows::audio_wasapi::{run_wasapi_capture, WasapiSource};
    use crate::platform::windows::encoder_aac::WindowsAacEncoder;
    use std::collections::VecDeque;
    use windows::Win32::Media::MediaFoundation::{
        MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
    }

    let result = (|| -> anyhow::Result<()> {
        let mut aac = WindowsAacEncoder::new(cfg.audio_bitrate_kbps)?;
        let _ = tx.send(OutPacket::AudioSeqHeader(
            flv::build_aac_sequence_header_48k_stereo(),
        ));

        let (game_tx, game_rx) = bounded::<Vec<f32>>(64);
        let (mic_tx, mic_rx) = bounded::<Vec<f32>>(64);

        let mut child_threads = Vec::new();
        if cfg.audio_mode != AudioCaptureMode::Disabled {
            let s = stop.clone();
            child_threads.push(thread::spawn(move || {
                let _ = run_wasapi_capture(WasapiSource::DesktopLoopback, game_tx, s);
            }));
        }
        if cfg.mic_enabled {
            let s = stop.clone();
            child_threads.push(thread::spawn(move || {
                let _ = run_wasapi_capture(WasapiSource::DefaultMicrophone, mic_tx, s);
            }));
        }

        let mut game_q: VecDeque<f32> = VecDeque::with_capacity(16384);
        let mut mic_q: VecDeque<f32> = VecDeque::with_capacity(16384);
        let mut game_frame = vec![0.0f32; AAC_FRAME_SAMPLES * 2];
        let mut mic_frame = vec![0.0f32; AAC_FRAME_SAMPLES * 2];
        let mut mixed_i16 = Vec::with_capacity(AAC_FRAME_SAMPLES * 2);
        let mut mixer = AudioMixer::new();

        // Sample-accurate 48 kHz audio clock locked to session_epoch (zero cumulative drift)
        let mut audio_frame_idx: u64 = 0;

        while !stop.load(Ordering::Relaxed) {
            let deadline = session_epoch
                + Duration::from_nanos((audio_frame_idx * 1024 * 1_000_000_000) / 48_000);
            sleep_until_precise(deadline, &stop);
            if stop.load(Ordering::Relaxed) {
                break;
            }

            while let Ok(chunk) = game_rx.try_recv() {
                if game_q.len() < 48_000 {
                    game_q.extend(chunk);
                }
            }
            while let Ok(chunk) = mic_rx.try_recv() {
                if mic_q.len() < 48_000 {
                    mic_q.extend(chunk);
                }
            }

            for s in &mut game_frame {
                *s = game_q.pop_front().unwrap_or(0.0);
            }
            for s in &mut mic_frame {
                *s = mic_q.pop_front().unwrap_or(0.0);
            }

            let game_vol = stats.game_volume_x100.load(Ordering::Relaxed) as f32 / 100.0;
            let game_muted = stats.game_muted.load(Ordering::Relaxed);
            let mic_vol = stats.mic_volume_x100.load(Ordering::Relaxed) as f32 / 100.0;
            let mic_muted = stats.mic_muted.load(Ordering::Relaxed) || !cfg.mic_enabled;
            let mic_gate_db =
                (stats.mic_gate_db_x10.load(Ordering::Relaxed) as f32 / 10.0) - 100.0;

            let (gdb, mdb) = mixer.mix_frame_to_i16(
                &game_frame,
                &mic_frame,
                game_vol,
                game_muted,
                mic_vol,
                mic_muted,
                mic_gate_db,
                &mut mixed_i16,
            );
            stats.set_game_peak_db(gdb);
            stats.set_mic_peak_db(mdb);

            let ts_ms = (audio_frame_idx * 1024 * 1000) / 48_000;
            audio_frame_idx += 1;

            if let Ok(frames) = aac.encode_pcm(&mixed_i16, ts_ms) {
                for (raw_aac, pkt_ts) in frames {
                    let tag = flv::build_aac_raw_tag(&raw_aac);
                    let _ = tx.try_send(OutPacket::AudioFrame { tag, ts_ms: pkt_ts });
                }
            }
        }

        for h in child_threads {
            let _ = h.join();
        }
        Ok(())
    })();

    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
    result
}
