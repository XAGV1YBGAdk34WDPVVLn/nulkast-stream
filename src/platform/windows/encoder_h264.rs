//! Zero-Copy Hardware H.264 GPU Encoder via Windows Media Foundation Hardware MFT
//! backed directly by NVIDIA NVENC (`NVIDIA H.264 Encoder MFT`) + `IMFDXGIDeviceManager`.
//!
//! Properly unlocks and drives BOTH Asynchronous Hardware MFTs (NVIDIA NVENC)
//! via `MF_TRANSFORM_ASYNC_UNLOCK` + `IMFMediaEventGenerator`, and Synchronous MFTs.

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFMediaType_Video,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;

// Media Foundation Event Types for Async Hardware MFTs
const ME_TRANSFORM_NEED_INPUT: u32 = 600;
const ME_TRANSFORM_HAVE_OUTPUT: u32 = 601;

// CodecAPI GUIDs for Twitch CBR + 2s Keyframe Interval + Low Latency
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_MEAN_BITRATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AVENC_COMMON_LOW_LATENCY: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

const E_AVENC_RATE_CONTROL_CBR: u32 = 0;
const E_AVENC_H264_PROFILE_HIGH: u32 = 100;
const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;

pub struct HardwareH264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: IMFDXGIDeviceManager,
    provides_samples: bool,
    output_buf_size: u32,
    pending_need_input: u32,
    pub friendly_name: String,
    frame_duration_100ns: i64,
}

impl HardwareH264Encoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .context("MFTEnumEx failed for hardware H.264 encoders")?;
        }

        if count == 0 || activates_ptr.is_null() {
            bail!("No hardware H.264 GPU encoder found (is NVIDIA driver installed?)");
        }

        let activates = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
        let mut chosen_idx: Option<usize> = None;
        let mut chosen_name = String::from("Hardware H.264 Encoder");

        for (i, act_opt) in activates.iter().enumerate() {
            if let Some(act) = act_opt {
                let name = read_friendly_name(act);
                if name.to_ascii_lowercase().contains("nvidia") {
                    chosen_idx = Some(i);
                    chosen_name = name;
                    break;
                }
                if chosen_idx.is_none() {
                    chosen_idx = Some(i);
                    chosen_name = name;
                }
            }
        }

        let idx = chosen_idx.ok_or_else(|| anyhow!("Hardware H.264 MFT list was empty"))?;
        let activate = activates[idx]
            .as_ref()
            .ok_or_else(|| anyhow!("Selected MFT activate was null"))?;
        let mft: IMFTransform = unsafe {
            activate
                .ActivateObject()
                .with_context(|| format!("Failed to activate {chosen_name}"))?
        };
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const _));
        }

        // CRITICAL: Unlock Asynchronous Hardware MFTs (NVIDIA H.264 Encoder MFT is async!)
        let mut is_async = false;
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0 {
                is_async = true;
                unsafe {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .context("Failed to unlock async hardware H.264 MFT")?;
                }
            }
        }

        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .context("Async MFT does not expose IMFMediaEventGenerator")?,
            )
        } else {
            None
        };

        // Bind D3D11 Device Manager for zero-copy GPU texture input
        let mut reset_token: u32 = 0;
        let mut dxgi_mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr_opt)
                .context("MFCreateDXGIDeviceManager failed")?;
        }
        let dxgi_manager =
            dxgi_mgr_opt.ok_or_else(|| anyhow!("DXGI device manager returned null"))?;
        unsafe {
            dxgi_manager
                .ResetDevice(d3d_device, reset_token)
                .context("IMFDXGIDeviceManager::ResetDevice failed")?;
            let mgr_unk: windows::core::IUnknown = dxgi_manager.cast()?;
            let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_unk.as_raw() as usize);
        }

        // Configure Twitch-compliant CBR + 2-second Keyframe Interval + Low Latency via ICodecAPI
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            unsafe {
                let v_cbr = VARIANT::from(E_AVENC_RATE_CONTROL_CBR);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE, &v_cbr);
                let v_bitrate = VARIANT::from(bitrate_kbps * 1000);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, &v_bitrate);
                let v_gop = VARIANT::from(fps * 2); // Exact 2-second keyframe interval for Twitch
                let _ = codec_api.SetValue(&CODECAPI_AVENC_MPV_GOP_SIZE, &v_gop);
                let v_lowlat = VARIANT::from(true);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_LOW_LATENCY, &v_lowlat);
            }
        }

        let frame_size = ((width as u64) << 32) | (height as u64);
        let frame_rate = ((fps as u64) << 32) | 1u64;
        let aspect_ratio = (1u64 << 32) | 1u64;

        // Output Media Type: H.264 High Profile
        let out_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_ratio)?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, E_AVENC_H264_PROFILE_HIGH)?;
            mft.SetOutputType(0, &out_type, 0)
                .context("SetOutputType(H.264) failed on hardware encoder")?;
        }

        // Input Media Type: NV12 GPU texture
        let in_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_ratio)?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType(NV12) failed on hardware encoder")?;
        }

        let out_stream_info = unsafe { mft.GetOutputStreamInfo(0)? };
        let provides_samples =
            (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buf_size = out_stream_info.cbSize.max(512 * 1024);

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            mft,
            event_gen,
            _dxgi_manager: dxgi_manager,
            provides_samples,
            output_buf_size,
            pending_need_input: 0,
            friendly_name: chosen_name,
            frame_duration_100ns: 10_000_000 / (fps.max(1) as i64),
        })
    }

    /// Submit an NV12 GPU texture directly to NVENC (zero CPU copy) and drain ready Annex-B H.264 packets.
    pub fn encode_texture(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        timestamp_ms: u64,
    ) -> Result<Vec<(Vec<u8>, u32)>> {
        let sample: IMFSample = unsafe { MFCreateSample()? };
        let dxgi_buf: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)
                .context("MFCreateDXGISurfaceBuffer failed")?
        };
        unsafe {
            sample.AddBuffer(&dxgi_buf)?;
            sample.SetSampleTime((timestamp_ms as i64) * 10_000)?;
            sample.SetSampleDuration(self.frame_duration_100ns)?;
        }

        if self.event_gen.is_some() {
            // Async Hardware MFT event-driven path (NVIDIA NVENC)
            let mut packets = Vec::new();

            // Drain any pending events first (collecting outputs & input credits)
            self.poll_async_events(&mut packets, false)?;

            // Wait briefly for at least one METransformNeedInput if we don't have credit yet
            if self.pending_need_input == 0 {
                self.poll_async_events(&mut packets, true)?;
            }

            if self.pending_need_input > 0 {
                self.pending_need_input -= 1;
                unsafe {
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
            }

            // Collect any immediately available output packets
            self.poll_async_events(&mut packets, false)?;
            Ok(packets)
        } else {
            // Synchronous MFT fallback path
            if unsafe { self.mft.ProcessInput(0, &sample, 0) }.is_err() {
                let mut out = self.drain_sync_outputs()?;
                unsafe {
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
                out.extend(self.drain_sync_outputs()?);
                return Ok(out);
            }
            self.drain_sync_outputs()
        }
    }

    fn poll_async_events(
        &mut self,
        packets: &mut Vec<(Vec<u8>, u32)>,
        wait_for_one_input: bool,
    ) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };

        let mut waited = false;
        loop {
            let flags = if wait_for_one_input && !waited && self.pending_need_input == 0 {
                waited = true;
                0 // Blocking wait for next MFT event (typically <0.5 ms on NVENC)
            } else {
                MF_EVENT_FLAG_NO_WAIT.0 as u32
            };

            let ev = match unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(flags)) } {
                Ok(e) => e,
                Err(_) => break,
            };

            let ev_type = unsafe { ev.GetType().unwrap_or(0) };
            match ev_type {
                ME_TRANSFORM_NEED_INPUT => {
                    self.pending_need_input += 1;
                }
                ME_TRANSFORM_HAVE_OUTPUT => {
                    if let Some(pkt) = self.read_one_output()? {
                        packets.push(pkt);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn drain_sync_outputs(&mut self) -> Result<Vec<(Vec<u8>, u32)>> {
        let mut packets = Vec::new();
        while let Some(pkt) = self.read_one_output()? {
            packets.push(pkt);
        }
        Ok(packets)
    }

    fn read_one_output(&mut self) -> Result<Option<(Vec<u8>, u32)>> {
        let sample_opt = if self.provides_samples {
            None
        } else {
            let s: IMFSample = unsafe { MFCreateSample()? };
            let b: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(self.output_buf_size)? };
            unsafe {
                s.AddBuffer(&b)?;
            }
            Some(s)
        };

        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample_opt),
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
            return Ok(None);
        }

        if let Some(sample) = sample_taken {
            let ts_ms = unsafe { sample.GetSampleTime().unwrap_or(0) / 10_000 }.max(0) as u32;
            let contig = unsafe { sample.ConvertToContiguousBuffer()? };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len: u32 = 0;
            unsafe {
                contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
                let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
                let result = if !slice.is_empty() {
                    Some((slice.to_vec(), ts_ms))
                } else {
                    None
                };
                contig.Unlock()?;
                return Ok(result);
            }
        }
        Ok(None)
    }
}

impl Drop for HardwareH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

fn read_friendly_name(act: &IMFActivate) -> String {
    let mut len: u32 = 0;
    unsafe {
        if act
            .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
            .map(|l| len = l)
            .is_ok()
            && len > 0
        {
            let mut buf = vec![0u16; (len as usize) + 1];
            if act
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
                .is_ok()
            {
                return String::from_utf16_lossy(&buf[..len as usize]);
            }
        }
    }
    "Hardware H.264 MFT".to_string()
}
