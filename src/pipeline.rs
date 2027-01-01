#[cfg(windows)]
use crate::abr::DynamicBitrateController;
#[cfg(windows)]
use crate::config::AudioCaptureMode;
use crate::config::AppConfig;
use crate::platform::CaptureTarget;
use crate::protocol::flv;
use crate::protocol::rtmp::RtmpPublisher;
use crate::stats::{StreamState, StreamStats};
use bytes::Bytes;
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
    VideoSeqHeader(Bytes),
    AudioSeqHeader(Bytes),
    VideoFrame {
        tag: Bytes,
        ts_ms: u32,
        is_keyframe: bool,
    },
    AudioFrame {
        tag: Bytes,
        ts_ms: u32,
    },
}

fn spawn_named<F>(name: &str, f: F) -> JoinHandle<()>
where
    F: FnOnce() + Send + 'static,
{
    thread::Builder::new()
        .name(name.to_string())
        .spawn(f)
        .expect("failed to spawn worker thread")
}

pub struct StreamPipeline {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl StreamPipeline {
    pub fn start(
        cfg: AppConfig,
        target: CaptureTarget,
        target_label: String,
        stats: Arc<StreamStats>,
    ) -> Self {
        stats.reset_session();
        tracing::info!(
            "Starting stream pipeline: target={target:?} ('{target_label}'), preset={:?}, bitrate={}kbps, dry_run={}",
            cfg.preset,
            cfg.video_bitrate_kbps,
            cfg.dry_run_local_test
        );
        let stop = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let (pkt_tx, pkt_rx) = bounded::<OutPacket>(240);
        // Single shared monotonic clock for sample-accurate A/V sync (0 ms lip-sync drift)
        let session_epoch = Instant::now();

        let mut handles = Vec::new();

        // 1. Network / Dry-Run Sink Thread
        {
            let stop = stop.clone();
            let force_idr = force_idr.clone();
            let stats = stats.clone();
            let cfg = cfg.clone();
            handles.push(spawn_named("nk-net", move || {
                run_network_loop(cfg, pkt_rx, stop, force_idr, stats);
                tracing::info!("Network thread exited");
            }));
        }

        // 2. Video + Audio Capture/Encode Threads (Windows native GPU + WASAPI)
        #[cfg(windows)]
        {
            let stop_v = stop.clone();
            let force_idr_v = force_idr.clone();
            let stats_v = stats.clone();
            let cfg_v = cfg.clone();
            let tx_v = pkt_tx.clone();
            handles.push(spawn_named("nk-video", move || {
                if let Err(e) = run_windows_video_loop(
                    cfg_v,
                    target,
                    target_label,
                    session_epoch,
                    tx_v,
                    stop_v.clone(),
                    force_idr_v,
                    stats_v.clone(),
                ) {
                    tracing::error!("Video pipeline error: {e:#}");
                    stats_v.set_state(StreamState::Error, format!("Video error: {e:#}"));
                    stop_v.store(true, Ordering::Relaxed);
                }
                tracing::info!("Video thread exited");
            }));

            let stop_a = stop.clone();
            let stats_a = stats.clone();
            let cfg_a = cfg.clone();
            let tx_a = pkt_tx;
            handles.push(spawn_named("nk-audio", move || {
                if let Err(e) =
                    run_windows_audio_loop(cfg_a, session_epoch, tx_a, stop_a, stats_a)
                {
                    tracing::warn!("Audio pipeline stopped: {e:#}");
                }
                tracing::info!("Audio thread exited");
            }));
        }

        #[cfg(not(windows))]
        {
            let _ = (target, target_label, pkt_tx, session_epoch);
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

    pub fn request_stop(&self) {
        if !self.stop.swap(true, Ordering::Relaxed) {
            tracing::info!("Stop requested");
        }
    }

    pub fn all_finished(&self) -> bool {
        self.handles.iter().all(|h| h.is_finished())
    }

    /// Join already-finished worker threads without blocking the UI thread.
    pub fn finish_if_done(&mut self, stats: &StreamStats) -> bool {
        if !self.all_finished() {
            return false;
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        if stats.state() != StreamState::Error {
            stats.set_state(StreamState::Idle, "Stopped");
        }
        true
    }

    /// Signal stop and join worker threads on a detached helper thread so closing
    /// the UI window never freezes waiting on Windows Media Foundation teardown.
    pub fn stop_nonblocking(mut self, stats: Arc<StreamStats>) {
        self.request_stop();
        let handles: Vec<JoinHandle<()>> = self.handles.drain(..).collect();
        let _ = thread::Builder::new()
            .name("nk-stop".to_string())
            .spawn(move || {
                for h in handles {
                    let _ = h.join();
                }
                if stats.state() != StreamState::Error {
                    stats.set_state(StreamState::Idle, "Stopped");
                }
                tracing::info!("Pipeline stopped cleanly");
            });
    }
}

/// Windows 10/11 high-resolution kernel waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// that delivers ~0.5 ms wakeup accuracy without `timeBeginPeriod(1)` or multi-ms CPU busy-spins.
#[cfg(windows)]
struct HighResWaitableTimer(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl HighResWaitableTimer {
    fn new() -> Self {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::{
            CreateWaitableTimerExW, CreateWaitableTimerW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerW(None, false, None))
            .unwrap_or(HANDLE::default())
        };
        Self(handle)
    }

    fn wait_until(&self, deadline: Instant, stop: &AtomicBool, spin_margin: Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        // Avoid invoking a second kernel wait for sub-quantum remainders (~450 us on Win10/11).
        const MIN_KERNEL_SLEEP: Duration = Duration::from_micros(450);
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline - now;
            if remaining > spin_margin + MIN_KERNEL_SLEEP {
                let sleep_dur = remaining - spin_margin;
                if !self.0.is_invalid() && !self.0 .0.is_null() {
                    let due_100ns = -((sleep_dur.as_nanos() / 100).max(1) as i64);
                    let ok = unsafe {
                        SetWaitableTimer(self.0, &due_100ns, 0, None, None, false).is_ok()
                    };
                    if ok {
                        unsafe {
                            let _ = WaitForSingleObject(self.0, 250);
                        }
                        continue;
                    }
                }
                thread::sleep(sleep_dur);
            } else if !spin_margin.is_zero() {
                std::hint::spin_loop();
            } else {
                break;
            }
        }
    }
}

#[cfg(windows)]
impl Drop for HighResWaitableTimer {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

fn run_network_loop(
    cfg: AppConfig,
    rx: Receiver<OutPacket>,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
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

    let mut cached_video_hdr: Option<Bytes> = None;
    let mut cached_audio_hdr: Option<Bytes> =
        Some(Bytes::from(flv::build_aac_sequence_header_48k_stereo()));
    let mut backoff_secs = 1u64;

    while !stop.load(Ordering::Relaxed) {
        stats.set_state(
            StreamState::Connecting,
            format!("Connecting to {}...", cfg.ingest_url),
        );

        let active_video_kbps = {
            let t = stats.target_bitrate_kbps();
            if t > 0 {
                t
            } else {
                cfg.video_bitrate_kbps
            }
        };

        let mut publisher = match RtmpPublisher::connect_and_publish(
            &cfg.ingest_url,
            &cfg.stream_key,
            width,
            height,
            fps,
            active_video_kbps,
            cfg.audio_bitrate_kbps,
        ) {
            Ok(p) => {
                backoff_secs = 1;
                force_idr.store(true, Ordering::Relaxed);
                tracing::info!(
                    "RTMP connected and publishing to {} ({width}x{height} @ {fps}fps, {active_video_kbps}kbps)",
                    cfg.ingest_url
                );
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
        let mut last_net_hb = Instant::now();
        let mut last_slow_send_log = Instant::now() - Duration::from_secs(10);
        let mut window_bytes: u64 = 0;
        let mut hb_bytes: u64 = 0;
        let mut peak_1s_kbps: u32 = 0;
        let mut video_hdrs_sent: u64 = 0;
        let mut video_frames_sent: u64 = 0;
        let mut audio_frames_sent: u64 = 0;
        let mut skipped_before_hdr: u64 = 0;
        let mut skipped_before_kf: u64 = 0;
        let mut v_sent_win: u64 = 0;
        let mut a_sent_win: u64 = 0;
        let mut send_count: u64 = 0;
        let mut send_ms_sum: f64 = 0.0;
        let mut send_ms_max: f64 = 0.0;
        let mut poll_ms_max: f64 = 0.0;
        let mut q_max: usize = 0;
        let mut net_err = false;

        while !stop.load(Ordering::Relaxed) {
            if last_poll.elapsed() >= Duration::from_millis(1000) {
                last_poll = Instant::now();
                let p0 = Instant::now();
                let poll_res = publisher.poll_server();
                let p_ms = p0.elapsed().as_secs_f64() * 1000.0;
                if p_ms > poll_ms_max {
                    poll_ms_max = p_ms;
                }
                if p_ms > 50.0 {
                    tracing::warn!("Slow RTMP poll_server: {p_ms:.1}ms");
                }
                if let Err(e) = poll_res {
                    net_err = true;
                    tracing::warn!("RTMP server poll error, reconnecting: {e:#}");
                    stats.set_state(
                        StreamState::Reconnecting,
                        format!("Server disconnected ({e}), reconnecting..."),
                    );
                    break;
                }
            }

            let cur_q = rx.len();
            if cur_q > q_max {
                q_max = cur_q;
            }

            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(pkt) => {
                    let s0 = Instant::now();
                    let is_video_frame = matches!(pkt, OutPacket::VideoFrame { .. });
                    let send_res = match pkt {
                        OutPacket::VideoSeqHeader(hdr) => {
                            cached_video_hdr = Some(hdr.clone());
                            sent_video_hdr = true;
                            video_hdrs_sent += 1;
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
                                skipped_before_hdr += 1;
                                continue;
                            }
                            if awaiting_keyframe {
                                if !is_keyframe {
                                    skipped_before_kf += 1;
                                    continue;
                                }
                                awaiting_keyframe = false;
                                tracing::info!("RTMP keyframe gate cleared; streaming video frames");
                            }
                            let mono_ts = ts_ms.max(last_video_ts);
                            last_video_ts = mono_ts;
                            video_frames_sent += 1;
                            v_sent_win += 1;
                            publisher.send_video(tag, mono_ts, !is_keyframe)
                        }
                        OutPacket::AudioFrame { tag, ts_ms } => {
                            let mono_ts = ts_ms.max(last_audio_ts);
                            last_audio_ts = mono_ts;
                            audio_frames_sent += 1;
                            a_sent_win += 1;
                            publisher.send_audio(tag, mono_ts)
                        }
                    };
                    let s_ms = s0.elapsed().as_secs_f64() * 1000.0;
                    send_count += 1;
                    send_ms_sum += s_ms;
                    if s_ms > send_ms_max {
                        send_ms_max = s_ms;
                    }

                    match send_res {
                        Ok(n) => {
                            if is_video_frame
                                && s_ms > 100.0
                                && last_slow_send_log.elapsed() >= Duration::from_secs(5)
                            {
                                last_slow_send_log = Instant::now();
                                tracing::warn!(
                                    "Slow RTMP send: {s_ms:.1}ms (q_depth={}/240, bytes={n})",
                                    rx.len()
                                );
                            }
                            window_bytes += n as u64;
                            hb_bytes += n as u64;
                            stats.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(e) => {
                            net_err = true;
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
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }

            let elapsed = window_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let kbps = ((window_bytes as f64 * 8.0) / elapsed / 1000.0) as u32;
                stats.set_bitrate_kbps(kbps);
                if kbps > peak_1s_kbps {
                    peak_1s_kbps = kbps;
                }
                window_bytes = 0;
                window_start = Instant::now();
            }

            let hb_elapsed = last_net_hb.elapsed().as_secs_f64();
            if hb_elapsed >= 30.0 {
                last_net_hb = Instant::now();
                let avg_30s_kbps = ((hb_bytes as f64 * 8.0) / hb_elapsed.max(0.001) / 1000.0) as u32;
                let send_avg = if send_count > 0 {
                    send_ms_sum / send_count as f64
                } else {
                    0.0
                };
                tracing::info!(
                    "Net heartbeat: state={:?}, bitrate={avg_30s_kbps}kbps (peak_1s={peak_1s_kbps}kbps), v_sent={v_sent_win}, a_sent={a_sent_win}, q_depth={}/240 (max={q_max}), send_avg={send_avg:.2}ms, send_max={send_ms_max:.1}ms, poll_max={poll_ms_max:.1}ms",
                    stats.state(),
                    rx.len(),
                );
                hb_bytes = 0;
                peak_1s_kbps = 0;
                v_sent_win = 0;
                a_sent_win = 0;
                send_count = 0;
                send_ms_sum = 0.0;
                send_ms_max = 0.0;
                poll_ms_max = 0.0;
                q_max = 0;
            }
        }

        if !net_err {
            publisher.disconnect_cleanly();
        }
        tracing::info!(
            "RTMP session summary: video_hdrs_sent={video_hdrs_sent}, video_frames_sent={video_frames_sent}, audio_frames_sent={audio_frames_sent}, skipped_before_hdr={skipped_before_hdr}, skipped_before_kf={skipped_before_kf}"
        );
    }
}

#[cfg(windows)]
fn run_windows_video_loop(
    cfg: AppConfig,
    target: CaptureTarget,
    target_label: String,
    session_epoch: Instant,
    tx: Sender<OutPacket>,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
) -> anyhow::Result<()> {
    use crate::platform::windows::capture_wgc::WgcGpuCapture;
    use crate::platform::windows::encoder::VideoEncoder;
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
        let mut capture = WgcGpuCapture::new(&target, width, height, fps)?;
        let d3d_device = capture.d3d_device.clone();
        let d3d_context = capture.d3d_context.clone();
        tracing::info!("WGC capture initialized ({width}x{height} @ {fps}fps)");
        let mut encoder = VideoEncoder::new(
            &d3d_device,
            &d3d_context,
            width,
            height,
            fps,
            cfg.video_bitrate_kbps,
        )?;
        tracing::info!("Hardware encoder initialized: {}", encoder.friendly_name());
        stats.set_encoder_name(encoder.friendly_name());
        stats.set_target_bitrate_kbps(cfg.video_bitrate_kbps);

        let mut next_tick = Instant::now();
        let timer = HighResWaitableTimer::new();
        let mut sent_sps_pps = false;
        let mut drop_until_keyframe = false;
        let mut requested_recovery_idr = false;
        let mut captured_frames: u64 = 0;
        let mut encoded_packets: u64 = 0;
        let mut keyframes: u64 = 0;
        let mut flv_tags: Vec<(Bytes, u32, bool, u32)> = Vec::with_capacity(4);

        if let Some(hdr) = encoder.avc_sequence_header() {
            let _ = tx.send(OutPacket::VideoSeqHeader(hdr));
            sent_sps_pps = true;
        }

        let target_title = match &target {
            CaptureTarget::WaitForWindow { title_pattern } => title_pattern.clone(),
            _ => crate::platform::window_title_key(&target_label).to_string(),
        };
        let mut standby = crate::standby::StandbyRenderer::new(
            crate::standby::STANDBY_WIDTH,
            crate::standby::STANDBY_HEIGHT,
            &target_title,
        );
        let mut last_standby_draw = Instant::now() - Duration::from_secs(1);
        let mut last_rebind_attempt = Instant::now() - Duration::from_secs(1);
        let mut last_heartbeat = Instant::now();
        let mut proc_sampler = crate::diag::ProcessSampler::new();
        let mut last_abr_tick = Instant::now();
        let mut abr = DynamicBitrateController::new(cfg.video_bitrate_kbps);
        let mut fps_window_start = Instant::now();
        let mut fps_window_frames = 0u32;
        let mut enc_ms_sum: f64 = 0.0;
        let mut enc_ms_max: f64 = 0.0;
        let mut enc_count: u64 = 0;
        let mut frame_bytes_sum: u64 = 0;
        let mut idr_bytes_sum: u64 = 0;
        let mut idr_count: u64 = 0;
        let mut qp_sum: u64 = 0;
        let mut qp_max: u32 = 0;
        let mut qp_count: u64 = 0;
        let mut wgc_new_frames: u64 = 0;
        let mut wgc_dup_frames: u64 = 0;
        let mut last_video_ts_ms: Option<u64> = None;
        let mut drop_events: u64 = 0;
        let mut dropped_in_burst: u64 = 0;

        if !capture.is_attached() {
            tracing::info!(
                "Starting in Vibing standby mode; waiting for window '{target_title}'..."
            );
            stats.set_status_message(format!("Vibing — waiting for '{target_title}'..."));
        }

        while !stop.load(Ordering::Relaxed) {
            if capture.is_attached() && !capture.is_target_alive() {
                tracing::warn!(
                    "Captured window '{target_title}' closed or replaced; switching to Vibing standby and waiting for restart..."
                );
                capture.detach();
                tracing::info!(
                    "Detached WGC session for '{target_title}'; streaming Vibing standby"
                );
                stats.set_status_message(format!(
                    "Vibing — waiting for '{target_title}' to reopen..."
                ));
                last_rebind_attempt = Instant::now();
            }

            if !capture.is_attached() && last_rebind_attempt.elapsed() >= Duration::from_millis(500)
            {
                last_rebind_attempt = Instant::now();
                let sources = crate::platform::enumerate_sources();
                if let Some(found) =
                    crate::platform::find_source_by_title_key(&sources, &target_title)
                {
                    match capture.rebind_target(&found.target) {
                        Ok(()) => {
                            tracing::info!(
                                "Reattached WGC capture to restarted window: {}",
                                found.label
                            );
                            stats.set_status_message(if cfg.dry_run_local_test {
                                "Local GPU benchmark (reattached)"
                            } else {
                                "Streaming live to Twitch (RTMPS)"
                            });
                        }
                        Err(e) => {
                            tracing::debug!("Rebind to '{}' pending: {e:#}", found.label);
                        }
                    }
                }
            }
            timer.wait_until(next_tick, &stop, Duration::from_micros(150));
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let tick_instant = next_tick;
            let now_after_wait = Instant::now();
            next_tick += frame_interval;
            let frame_ts_instant = if now_after_wait > next_tick + frame_interval * 4 {
                next_tick = now_after_wait + frame_interval;
                now_after_wait
            } else {
                tick_instant
            };
            let raw_ts_ms = frame_ts_instant
                .saturating_duration_since(session_epoch)
                .as_millis() as u64;
            let ts_ms = match last_video_ts_ms {
                Some(prev) => raw_ts_ms.max(prev + 1),
                None => raw_ts_ms,
            };
            last_video_ts_ms = Some(ts_ms);

            let t0 = Instant::now();
            let nv12_tex = if capture.is_attached() {
                match capture.acquire_nv12_texture()? {
                    Some((tex, is_new)) => {
                        standby.release_buffers();
                        if is_new {
                            wgc_new_frames += 1;
                        } else {
                            wgc_dup_frames += 1;
                        }
                        tex
                    }
                    None => {
                        if last_standby_draw.elapsed() >= Duration::from_millis(33)
                            || !capture.has_nv12_frame()
                        {
                            let bgra = standby.render(session_epoch.elapsed().as_secs_f32());
                            last_standby_draw = Instant::now();
                            capture.render_standby_frame(
                                bgra,
                                crate::standby::STANDBY_WIDTH,
                                crate::standby::STANDBY_HEIGHT,
                            )?
                        } else {
                            capture.duplicate_current_nv12().unwrap()
                        }
                    }
                }
            } else if last_standby_draw.elapsed() >= Duration::from_millis(33)
                || !capture.has_nv12_frame()
            {
                let bgra = standby.render(session_epoch.elapsed().as_secs_f32());
                last_standby_draw = Instant::now();
                capture.render_standby_frame(
                    bgra,
                    crate::standby::STANDBY_WIDTH,
                    crate::standby::STANDBY_HEIGHT,
                )?
            } else {
                capture.duplicate_current_nv12().unwrap()
            };
            captured_frames += 1;

            if drop_until_keyframe && !requested_recovery_idr && tx.len() < 180 {
                force_idr.store(true, Ordering::Relaxed);
                requested_recovery_idr = true;
            }
            let req_idr = force_idr.swap(false, Ordering::Relaxed);
            let (new_hdr_opt, name_changed) = encoder.encode_to_flv(
                &d3d_device,
                &d3d_context,
                nv12_tex,
                ts_ms,
                width,
                height,
                fps,
                abr.current_kbps(),
                req_idr,
                !sent_sps_pps,
                &stop,
                &mut flv_tags,
            )?;
            if name_changed {
                stats.set_encoder_name(encoder.friendly_name());
            }
            if let Some(new_hdr) = new_hdr_opt {
                let _ = tx.send(OutPacket::VideoSeqHeader(new_hdr));
                sent_sps_pps = true;
            }

            let encode_ms = t0.elapsed().as_secs_f32() * 1000.0;
            stats.set_encode_ms(encode_ms);
            enc_ms_sum += encode_ms as f64;
            if encode_ms as f64 > enc_ms_max {
                enc_ms_max = encode_ms as f64;
            }
            enc_count += 1;

            for (tag, pkt_ts_ms, is_keyframe, avg_qp) in flv_tags.drain(..) {
                encoded_packets += 1;
                frame_bytes_sum += tag.len() as u64;
                if avg_qp > 0 {
                    qp_sum += avg_qp as u64;
                    if avg_qp > qp_max {
                        qp_max = avg_qp;
                    }
                    qp_count += 1;
                }
                if is_keyframe {
                    idr_bytes_sum += tag.len() as u64;
                    idr_count += 1;
                    if keyframes == 0 {
                        tracing::info!("First encoded H.264 IDR keyframe ({}B)", tag.len());
                    }
                    keyframes += 1;
                }
                let pkt = OutPacket::VideoFrame {
                    tag,
                    ts_ms: pkt_ts_ms,
                    is_keyframe,
                };
                if drop_until_keyframe {
                    if !is_keyframe {
                        dropped_in_burst += 1;
                        stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if tx.try_send(pkt).is_ok() {
                        tracing::info!(
                            "Recovered on IDR keyframe after skipping {dropped_in_burst} frames (q_depth={}/240)",
                            tx.len()
                        );
                        drop_until_keyframe = false;
                        requested_recovery_idr = false;
                        dropped_in_burst = 0;
                        stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                        fps_window_frames += 1;
                    } else {
                        dropped_in_burst += 1;
                        stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                } else if tx.try_send(pkt).is_err() {
                    drop_until_keyframe = true;
                    requested_recovery_idr = false;
                    drop_events += 1;
                    dropped_in_burst = 1;
                    tracing::warn!(
                        "Packet queue full ({}/240); dropping until next IDR keyframe (bitrate={}kbps)",
                        tx.len(),
                        stats.bitrate_kbps()
                    );
                    stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                } else {
                    stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                    fps_window_frames += 1;
                }
            }

            let fps_elapsed = fps_window_start.elapsed().as_secs_f32();
            if fps_elapsed >= 1.0 {
                stats.set_fps(fps_window_frames as f32 / fps_elapsed);
                fps_window_frames = 0;
                fps_window_start = Instant::now();
            }

            if !cfg.dry_run_local_test
                && stats.state() == StreamState::Live
                && last_abr_tick.elapsed() >= Duration::from_secs(1)
            {
                last_abr_tick = Instant::now();
                let prev_kbps = abr.current_kbps();
                if let Some(new_kbps) = abr.tick_1s(tx.len(), 240) {
                    match encoder.set_bitrate_kbps(new_kbps) {
                        Ok(()) => {
                            stats.set_target_bitrate_kbps(new_kbps);
                            tracing::info!(
                                "Adaptive bitrate: {prev_kbps} -> {new_kbps} kbps (q_depth={}/240, measured={}kbps)",
                                tx.len(),
                                stats.bitrate_kbps()
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Adaptive bitrate reconfigure ({prev_kbps} -> {new_kbps} kbps) failed: {e:#}"
                            );
                        }
                    }
                }
            }

            let hb_elapsed = last_heartbeat.elapsed().as_secs_f64();
            if hb_elapsed >= 30.0 {
                last_heartbeat = Instant::now();
                let enc_avg = if enc_count > 0 {
                    enc_ms_sum / enc_count as f64
                } else {
                    0.0
                };
                let frame_kb = if enc_count > 0 {
                    (frame_bytes_sum as f64 / enc_count as f64) / 1024.0
                } else {
                    0.0
                };
                let idr_kb = if idr_count > 0 {
                    (idr_bytes_sum as f64 / idr_count as f64) / 1024.0
                } else {
                    0.0
                };
                let qp_avg = if qp_count > 0 {
                    qp_sum as f64 / qp_count as f64
                } else {
                    0.0
                };
                let wgc_fps = wgc_new_frames as f64 / hb_elapsed.max(0.001);
                tracing::info!(
                    "Video heartbeat: attached={}, state={:?}, fps={:.1}, wgc_fps={wgc_fps:.1}, dup={wgc_dup_frames}, target={}kbps, enc_avg={enc_avg:.2}ms, enc_max={enc_ms_max:.1}ms, qp_avg={qp_avg:.1}, qp_max={qp_max}, frame_kb={frame_kb:.1}, idr_kb={idr_kb:.1}, q_depth={}/240, encoded={}, dropped={}, drop_events={drop_events}, wgc_age={:.1}s",
                    capture.is_attached(),
                    stats.state(),
                    stats.fps(),
                    abr.current_kbps(),
                    tx.len(),
                    stats.frames_encoded.load(Ordering::Relaxed),
                    stats.frames_dropped.load(Ordering::Relaxed),
                    capture.secs_since_last_frame(),
                );
                let snap = proc_sampler.sample();
                let up = stats.uptime_secs();
                let (uh, um, us) = (up / 3600, (up % 3600) / 60, up % 60);
                tracing::info!(
                    "Sys heartbeat: uptime={uh:02}:{um:02}:{us:02}, cpu={:.2}% ({:.2} cores), ram_ws={:.1}MB, ram_priv={:.1}MB, handles={}",
                    snap.cpu_sys_pct,
                    snap.cpu_cores,
                    snap.working_set_mb,
                    snap.private_mb,
                    snap.handles,
                );
                enc_ms_sum = 0.0;
                enc_ms_max = 0.0;
                enc_count = 0;
                frame_bytes_sum = 0;
                idr_bytes_sum = 0;
                idr_count = 0;
                qp_sum = 0;
                qp_max = 0;
                qp_count = 0;
                wgc_new_frames = 0;
                wgc_dup_frames = 0;
            }
        }
        tracing::info!(
            "Video summary: captured={captured_frames}, encoded={encoded_packets}, keyframes={keyframes}, sent_sps_pps={sent_sps_pps}"
        );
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
    use crate::audio::mixer::{AudioMixer, AudioRingBuffer, AAC_FRAME_SAMPLES};
    use crate::platform::windows::audio_wasapi::{run_wasapi_capture, WasapiSource};
    use crate::platform::windows::encoder_aac::WindowsAacEncoder;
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
        let _ = tx.send(OutPacket::AudioSeqHeader(Bytes::from(
            flv::build_aac_sequence_header_48k_stereo(),
        )));

        const MAX_AUDIO_QUEUE_SAMPLES: usize = 9_600; // ~100 ms of 48 kHz stereo
        let game_ring = Arc::new(AudioRingBuffer::new(MAX_AUDIO_QUEUE_SAMPLES));
        let mic_ring = Arc::new(AudioRingBuffer::new(MAX_AUDIO_QUEUE_SAMPLES));

        let mut child_threads = Vec::new();
        if cfg.audio_mode != AudioCaptureMode::Disabled {
            let s = stop.clone();
            let r = game_ring.clone();
            let st = stats.clone();
            child_threads.push(spawn_named("nk-wasapi-game", move || {
                let _ = run_wasapi_capture(WasapiSource::DesktopLoopback, r, st, s);
            }));
        }
        if cfg.mic_enabled {
            let s = stop.clone();
            let r = mic_ring.clone();
            let st = stats.clone();
            child_threads.push(spawn_named("nk-wasapi-mic", move || {
                let _ = run_wasapi_capture(WasapiSource::DefaultMicrophone, r, st, s);
            }));
        }

        let mut game_frame = vec![0.0f32; AAC_FRAME_SAMPLES * 2];
        let mut mic_frame = vec![0.0f32; AAC_FRAME_SAMPLES * 2];
        let mut mixed_i16 = Vec::with_capacity(AAC_FRAME_SAMPLES * 2);
        let mut aac_tags: Vec<(Bytes, u32)> = Vec::with_capacity(2);
        let mut mixer = AudioMixer::new();
        let timer = HighResWaitableTimer::new();

        // Sample-accurate 48 kHz audio clock locked to session_epoch (zero cumulative drift)
        let mut audio_frame_idx: u64 = 0;
        let mut last_audio_hb = Instant::now();
        let mut aac_sent_win: u64 = 0;
        let mut aac_dropped_win: u64 = 0;
        let mut game_underrun_frames: u64 = 0;
        let mut game_peak_max_db: f32 = -100.0;
        let mut mic_peak_max_db: f32 = -100.0;

        while !stop.load(Ordering::Relaxed) {
            let deadline = session_epoch
                + Duration::from_nanos((audio_frame_idx * 1024 * 1_000_000_000) / 48_000);
            timer.wait_until(deadline, &stop, Duration::ZERO);
            if stop.load(Ordering::Relaxed) {
                break;
            }

            let popped_game = game_ring.pop_into(&mut game_frame);
            if cfg.audio_mode != AudioCaptureMode::Disabled && popped_game < game_frame.len() {
                game_underrun_frames += 1;
            }
            let _ = mic_ring.pop_into(&mut mic_frame);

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
            if gdb > game_peak_max_db {
                game_peak_max_db = gdb;
            }
            if mdb > mic_peak_max_db {
                mic_peak_max_db = mdb;
            }

            let ts_ms = (audio_frame_idx * 1024 * 1000) / 48_000;
            audio_frame_idx += 1;

            if aac.encode_pcm_into_flv(&mixed_i16, ts_ms, &mut aac_tags).is_ok() {
                for (tag, pkt_ts) in aac_tags.drain(..) {
                    if tx.try_send(OutPacket::AudioFrame { tag, ts_ms: pkt_ts }).is_ok() {
                        aac_sent_win += 1;
                    } else {
                        aac_dropped_win += 1;
                    }
                }
            }

            if last_audio_hb.elapsed() >= Duration::from_secs(30) {
                last_audio_hb = Instant::now();
                let overruns_trimmed = game_ring.take_overruns() + mic_ring.take_overruns();
                tracing::info!(
                    "Audio heartbeat: aac_sent={aac_sent_win}, aac_dropped={aac_dropped_win}, game_peak={game_peak_max_db:.1}dB, mic_peak={mic_peak_max_db:.1}dB, game_q={}, mic_q={}, underruns={game_underrun_frames}, overruns_trimmed={overruns_trimmed}",
                    game_ring.len(),
                    mic_ring.len(),
                );
                aac_sent_win = 0;
                aac_dropped_win = 0;
                game_underrun_frames = 0;
                game_peak_max_db = -100.0;
                mic_peak_max_db = -100.0;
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
