//! Lightweight WASAPI audio capture for Desktop Loopback and Microphone.
//! Resamples captured audio directly to 48 kHz stereo f32 and sends into a bounded channel.

use crate::audio::mixer::resample_to_48k_stereo;
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiSource {
    DesktopLoopback,
    DefaultMicrophone,
}

/// Runs a WASAPI capture loop on the current thread until `stop` becomes true.
pub fn run_wasapi_capture(
    source: WasapiSource,
    tx: Sender<Vec<f32>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let result = capture_inner(source, tx, stop);

    unsafe {
        CoUninitialize();
    }
    result
}

fn capture_inner(
    source: WasapiSource,
    tx: Sender<Vec<f32>>,
    stop: Arc<AtomicBool>,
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

    let audio_client: IAudioClient = unsafe {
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
    let bits_per_sample = mix_fmt.wBitsPerSample;

    // 40 ms shared-mode buffer (low latency, zero glitches)
    let buffer_duration_100ns: i64 = 400_000;
    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                buffer_duration_100ns,
                0,
                mix_fmt_ptr,
                None,
            )
            .context("IAudioClient::Initialize failed")?;
        CoTaskMemFree(Some(mix_fmt_ptr as *const _));
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client
            .GetService()
            .context("Failed to get IAudioCaptureClient")?
    };

    unsafe {
        audio_client.Start().context("IAudioClient::Start failed")?;
    }

    let mut scratch_in: Vec<f32> = Vec::with_capacity(4096);
    let mut scratch_48k: Vec<f32> = Vec::with_capacity(4096);

    while !stop.load(Ordering::Relaxed) {
        let mut packet_frames = unsafe { capture_client.GetNextPacketSize().unwrap_or(0) };
        if packet_frames == 0 {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        }

        while packet_frames > 0 && !stop.load(Ordering::Relaxed) {
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut buf_flags: u32 = 0;

            let hr = unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut buf_flags,
                    None,
                    None,
                )
            };
            if hr.is_err() {
                break;
            }

            scratch_in.clear();
            let total_samples = (num_frames as usize) * channels;
            if (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                scratch_in.resize(total_samples, 0.0);
            } else if bits_per_sample == 32 {
                let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const f32, total_samples) };
                scratch_in.extend_from_slice(slice);
            } else if bits_per_sample == 16 {
                let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const i16, total_samples) };
                scratch_in.extend(slice.iter().map(|&s| s as f32 / 32768.0));
            }

            unsafe {
                let _ = capture_client.ReleaseBuffer(num_frames);
            }

            if !scratch_in.is_empty() {
                scratch_48k.clear();
                resample_to_48k_stereo(&scratch_in, channels, sample_rate, &mut scratch_48k);
                if !scratch_48k.is_empty() {
                    let cap = scratch_48k.capacity();
                    let chunk = std::mem::replace(&mut scratch_48k, Vec::with_capacity(cap));
                    let _ = tx.try_send(chunk);
                }
            }

            packet_frames = unsafe { capture_client.GetNextPacketSize().unwrap_or(0) };
        }
    }

    unsafe {
        let _ = audio_client.Stop();
    }
    Ok(())
}
