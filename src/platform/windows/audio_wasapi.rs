//! Lightweight event-driven WASAPI audio capture for Desktop Loopback and Microphone.
//! Decodes & resamples directly into a pre-allocated `AudioRingBuffer` (0 heap allocations/sec).

use crate::audio::mixer::{
    decode_pcm_bytes, resample_to_48k_stereo, AudioRingBuffer, PcmSampleFormat,
};
use anyhow::{bail, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// KSDATAFORMAT_SUBTYPE_PCM:        {00000001-0000-0010-8000-00aa00389b71}
const SUBTYPE_PCM_LE: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: {00000003-0000-0010-8000-00aa00389b71}
const SUBTYPE_IEEE_FLOAT_LE: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn detect_pcm_format(mix_fmt_ptr: *const WAVEFORMATEX) -> Result<PcmSampleFormat> {
    let mix_fmt = unsafe { *mix_fmt_ptr };
    let bits = mix_fmt.wBitsPerSample;

    match mix_fmt.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT if bits == 32 => Ok(PcmSampleFormat::Float32),
        WAVE_FORMAT_PCM => match bits {
            16 => Ok(PcmSampleFormat::Int16),
            24 => Ok(PcmSampleFormat::Int24),
            32 => Ok(PcmSampleFormat::Int32),
            _ => bail!("Unsupported PCM bit depth: {bits}"),
        },
        WAVE_FORMAT_EXTENSIBLE if mix_fmt.cbSize >= 22 => {
            let base = mix_fmt_ptr as *const u8;
            let subformat_offset = std::mem::size_of::<WAVEFORMATEX>() + 6;
            let mut guid_bytes = [0u8; 16];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    base.add(subformat_offset),
                    guid_bytes.as_mut_ptr(),
                    16,
                );
            }
            if guid_bytes == SUBTYPE_IEEE_FLOAT_LE && bits == 32 {
                Ok(PcmSampleFormat::Float32)
            } else if guid_bytes == SUBTYPE_PCM_LE {
                match bits {
                    16 => Ok(PcmSampleFormat::Int16),
                    24 => Ok(PcmSampleFormat::Int24),
                    32 => Ok(PcmSampleFormat::Int32),
                    _ => bail!("Unsupported extensible PCM bit depth: {bits}"),
                }
            } else {
                bail!("Unsupported WASAPI extensible audio subformat ({bits}-bit)")
            }
        }
        tag => bail!("Unsupported WASAPI wave format tag: 0x{tag:04x} ({bits}-bit)"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiSource {
    DesktopLoopback,
    DefaultMicrophone,
}

/// Runs an event-driven WASAPI capture loop on the current thread until `stop` becomes true.
/// Automatically recovers if the default audio device disconnects or changes.
pub fn run_wasapi_capture(
    source: WasapiSource,
    ring: Arc<AudioRingBuffer>,
    stats: Arc<crate::stats::StreamStats>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = capture_inner(source, &ring, &stats, &stop) {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tracing::warn!("WASAPI {source:?} interrupted ({e:#}); retrying in 500ms");
            for _ in 0..10 {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    unsafe {
        CoUninitialize();
    }
    Ok(())
}

fn capture_inner(
    source: WasapiSource,
    ring: &AudioRingBuffer,
    stats: &crate::stats::StreamStats,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("Failed to create MMDeviceEnumerator")?
    };

    let (flow, flags) = match source {
        WasapiSource::DesktopLoopback => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
        WasapiSource::DefaultMicrophone => (eCapture, 0),
    };

    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .context("Failed to get default WASAPI audio endpoint")?
    };

    let mut audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("Failed to activate IAudioClient")?
    };

    let mix_fmt_ptr: *mut WAVEFORMATEX = unsafe {
        audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed")?
    };
    let mix_fmt = unsafe { *mix_fmt_ptr };
    let channels = mix_fmt.nChannels as usize;
    let sample_rate = mix_fmt.nSamplesPerSec;
    let sample_fmt = match detect_pcm_format(mix_fmt_ptr) {
        Ok(f) => f,
        Err(e) => {
            unsafe { CoTaskMemFree(Some(mix_fmt_ptr as *const _)) };
            return Err(e);
        }
    };
    let bytes_per_sample = (mix_fmt.wBitsPerSample / 8) as usize;

    // Prefer kernel event-driven WASAPI wakeup (0 polling CPU); re-activate fresh IAudioClient on fallback
    let mut event_guard: Option<EventGuard> = None;
    let mut using_event = false;
    let init_res = (|| -> Result<()> {
        if let Ok(ev) = unsafe { CreateEventW(None, false, false, None) } {
            let guard = EventGuard(ev);
            let ev_init = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    200_000, // 20 ms low-latency event buffer
                    0,
                    mix_fmt_ptr,
                    None,
                )
            };
            if ev_init.is_ok() && unsafe { audio_client.SetEventHandle(guard.0) }.is_ok() {
                using_event = true;
                event_guard = Some(guard);
                return Ok(());
            }
            // WASAPI permits Initialize only once per IAudioClient instance; activate a fresh one.
            audio_client = unsafe {
                device
                    .Activate(CLSCTX_ALL, None)
                    .context("Failed to re-activate IAudioClient for fallback")?
            };
        }
        unsafe {
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    400_000, // 40 ms shared buffer fallback
                    0,
                    mix_fmt_ptr,
                    None,
                )
                .context("IAudioClient::Initialize failed")
        }
    })();

    unsafe {
        CoTaskMemFree(Some(mix_fmt_ptr as *const _));
    }
    init_res?;

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("Failed to get IAudioCaptureClient")?
    };

    unsafe {
        audio_client.Start().context("IAudioClient::Start failed")?;
    }
    tracing::info!(
        "WASAPI {source:?}: {sample_rate}Hz, {channels}ch, fmt={sample_fmt:?}, fast_48k_stereo={}, event_driven={using_event}",
        sample_rate == 48_000 && channels == 2
    );

    let mut scratch_in: Vec<f32> = Vec::with_capacity(4096);
    let mut scratch_48k: Vec<f32> = Vec::with_capacity(4096);

    let loop_res = (|| -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            let mut packet_frames = unsafe {
                capture_client
                    .GetNextPacketSize()
                    .context("IAudioCaptureClient::GetNextPacketSize failed")?
            };
            if packet_frames == 0 {
                if let Some(ref ev) = event_guard {
                    unsafe {
                        let _ = WaitForSingleObject(ev.0, 15);
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(8));
                }
                continue;
            }

            while packet_frames > 0 && !stop.load(Ordering::Relaxed) {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut buf_flags: u32 = 0;

                unsafe {
                    capture_client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                        .context("IAudioCaptureClient::GetBuffer failed")?;
                }

                let is_muted = match source {
                    WasapiSource::DesktopLoopback => stats.game_muted.load(Ordering::Relaxed),
                    WasapiSource::DefaultMicrophone => stats.mic_muted.load(Ordering::Relaxed),
                };
                if is_muted {
                    unsafe {
                        let _ = capture_client.ReleaseBuffer(num_frames);
                    }
                    packet_frames = unsafe {
                        capture_client
                            .GetNextPacketSize()
                            .context("IAudioCaptureClient::GetNextPacketSize failed")?
                    };
                    continue;
                }

                let total_samples = (num_frames as usize) * channels;
                let is_silent =
                    (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();

                scratch_in.clear();
                if is_silent {
                    scratch_in.resize(total_samples, 0.0);
                } else {
                    let byte_len = total_samples * bytes_per_sample;
                    let raw = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                    decode_pcm_bytes(raw, sample_fmt, &mut scratch_in);
                }
                unsafe {
                    let _ = capture_client.ReleaseBuffer(num_frames);
                }

                if !scratch_in.is_empty() {
                    if sample_rate == 48_000 && channels == 2 {
                        ring.push_slice(&scratch_in);
                    } else {
                        scratch_48k.clear();
                        resample_to_48k_stereo(
                            &scratch_in,
                            channels,
                            sample_rate,
                            &mut scratch_48k,
                        );
                        if !scratch_48k.is_empty() {
                            ring.push_slice(&scratch_48k);
                        }
                    }
                }

                packet_frames = unsafe {
                    capture_client
                        .GetNextPacketSize()
                        .context("IAudioCaptureClient::GetNextPacketSize failed")?
                };
            }
        }
        Ok(())
    })();

    unsafe {
        let _ = audio_client.Stop();
    }
    loop_res
}
