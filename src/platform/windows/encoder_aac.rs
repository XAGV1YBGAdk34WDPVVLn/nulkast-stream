//! Native Windows Media Foundation AAC-LC Encoder (`CLSID_AACMFTEncoder`).
//! Zero external libraries: 48 kHz Stereo 160 kbps AAC-LC matching Twitch ingest spec.

use crate::protocol::flv;
use anyhow::{Context, Result};
use bytes::Bytes;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFMediaType_Audio, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

// Standard Windows CLSID_AACMFTEncoder
const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);

pub struct WindowsAacEncoder {
    mft: IMFTransform,
    in_sample: IMFSample,
    in_buf: IMFMediaBuffer,
    out_sample: IMFSample,
    out_buf: IMFMediaBuffer,
    output_buf_size: u32,
}

impl WindowsAacEncoder {
    pub fn new(bitrate_kbps: u32) -> Result<Self> {
        let mft: IMFTransform = unsafe {
            CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_INPROC_SERVER)
                .context("Failed to instantiate Windows AAC MFT Encoder")?
        };

        // 1. Input: 48 kHz, 2ch, 16-bit PCM
        let in_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            in_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType(PCM 48kHz stereo) failed on AAC MFT")?;
        }

        // 2. Output: 48 kHz, 2ch, Raw AAC-LC (payload type 0 = raw AAC for FLV/RTMP)
        let bytes_per_sec = match bitrate_kbps {
            0..=112 => 12_000,  // 96 kbps
            113..=144 => 16_000, // 128 kbps
            145..=176 => 20_000, // 160 kbps (Twitch recommended)
            _ => 24_000,         // 192 kbps
        };

        let out_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
            out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // Raw AAC frames (no ADTS)
            out_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            mft.SetOutputType(0, &out_type, 0)
                .context("SetOutputType(AAC-LC) failed on AAC MFT")?;
        }

        let info = unsafe { mft.GetOutputStreamInfo(0)? };
        let output_buf_size = info.cbSize.max(8192);

        // Pre-allocate reusable input/output COM samples & buffers (0 COM allocations/sec in audio loop)
        let in_sample: IMFSample = unsafe { MFCreateSample()? };
        let in_buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(8192)? };
        unsafe {
            in_sample.AddBuffer(&in_buf)?;
        }
        let out_sample: IMFSample = unsafe { MFCreateSample()? };
        let out_buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(output_buf_size)? };
        unsafe {
            out_sample.AddBuffer(&out_buf)?;
        }

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let actual_kbps = (bytes_per_sec * 8) / 1000;
        tracing::info!(
            "AAC-LC MFT initialized: 48000Hz stereo, {actual_kbps}kbps (out_buf={output_buf_size}B)"
        );

        Ok(Self {
            mft,
            in_sample,
            in_buf,
            out_sample,
            out_buf,
            output_buf_size,
        })
    }

    /// Encode interleaved 16-bit stereo PCM (1024 stereo samples = 2048 i16s) directly into
    /// FLV AAC raw tags (`Bytes`), avoiding intermediate raw-AAC `Vec<u8>` allocations.
    pub fn encode_pcm_into_flv(
        &mut self,
        pcm_i16: &[i16],
        timestamp_ms: u64,
        out_tags: &mut Vec<(Bytes, u32)>,
    ) -> Result<()> {
        out_tags.clear();
        let byte_len = (pcm_i16.len() * 2) as u32;
        if byte_len > 8192 {
            let fresh_buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(byte_len)? };
            unsafe {
                self.in_sample.RemoveAllBuffers()?;
                self.in_sample.AddBuffer(&fresh_buf)?;
            }
            self.in_buf = fresh_buf;
        }

        unsafe {
            let mut dst: *mut u8 = std::ptr::null_mut();
            self.in_buf.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(pcm_i16.as_ptr() as *const u8, dst, byte_len as usize);
            self.in_buf.Unlock()?;
            self.in_buf.SetCurrentLength(byte_len)?;

            self.in_sample.SetSampleTime((timestamp_ms as i64) * 10_000)?;
            let stereo_samples = (pcm_i16.len() / 2) as i64;
            let duration_100ns = (stereo_samples * 10_000_000) / 48_000;
            self.in_sample.SetSampleDuration(duration_100ns)?;
        }

        if unsafe { self.mft.ProcessInput(0, &self.in_sample, 0) }.is_err() {
            self.drain_outputs(out_tags)?;
            unsafe {
                self.mft
                    .ProcessInput(0, &self.in_sample, 0)
                    .context("AAC MFT ProcessInput failed after draining output")?;
            }
        }

        self.drain_outputs(out_tags)?;
        Ok(())
    }

    fn drain_outputs(&mut self, out_tags: &mut Vec<(Bytes, u32)>) -> Result<()> {
        let _ = self.output_buf_size;
        loop {
            unsafe {
                let _ = self.out_buf.SetCurrentLength(0);
            }
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(self.out_sample.clone())),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;

            let hr = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            let sample_taken = unsafe { std::mem::ManuallyDrop::take(&mut out_buf.pSample) };
            let _events_taken = unsafe { std::mem::ManuallyDrop::take(&mut out_buf.pEvents) };

            if hr.is_err() {
                break;
            }

            if let Some(s) = sample_taken {
                let ts_ms = unsafe { s.GetSampleTime().unwrap_or(0) / 10_000 }.max(0) as u32;
                let contig = unsafe { s.ConvertToContiguousBuffer()? };
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                unsafe {
                    contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
                    let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
                    if !slice.is_empty() {
                        out_tags.push((Bytes::from(flv::build_aac_raw_tag(slice)), ts_ms));
                    }
                    contig.Unlock()?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for WindowsAacEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
