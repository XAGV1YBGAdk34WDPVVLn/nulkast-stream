//! Zero-Copy Hardware H.264 GPU Encoder via Windows Media Foundation Hardware MFT
//! backed directly by NVIDIA NVENC / DX12 Hardware MFT (`IMFDXGIDeviceManager`),
//! with automatic fallback to CPU-staged NV12 (`MFCreateMemoryBuffer`) if DXGI interop fails.

use anyhow::{anyhow, bail, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFTEnum2,
    MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFMediaType_Video, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;

// Media Foundation Event Types for Async Hardware MFTs
const ME_ERROR: u32 = 1;
const ME_TRANSFORM_NEED_INPUT: u32 = 600;
const ME_TRANSFORM_HAVE_OUTPUT: u32 = 601;

// CodecAPI GUIDs for Twitch CBR + 2s Keyframe Interval + Low Latency + 0 B-frames
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_MEAN_BITRATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AVENC_COMMON_LOW_LATENCY: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AVENC_H264_CABAC_ENABLE: GUID =
    GUID::from_u128(0xee6cad62_d305_4248_a50e_e1b255f7caf8);
const CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AVENC_COMMON_BUFFER_SIZE: GUID =
    GUID::from_u128(0x0db96574_b6a4_4c8b_8106_3773de0310cd);
const CODECAPI_AVENC_VIDEO_FORCE_KEYFRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);

const MF_E_TRANSFORM_STREAM_CHANGE: i32 = 0xC00D6D61u32 as i32;
const MF_E_TRANSFORM_NEED_MORE_INPUT: i32 = 0xC00D6D72u32 as i32;
const E_UNEXPECTED: i32 = 0x8000FFFFu32 as i32;

const E_AVENC_RATE_CONTROL_CBR: u32 = 0;
const E_AVENC_H264_PROFILE_HIGH: u32 = 100;
const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;

/// Releases every `Option<IMFActivate>` COM pointer returned by `MFTEnumEx`/`MFTEnum2`
/// before freeing the outer CoTaskMem array, even on early error returns.
struct ActivateArrayGuard {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl Drop for ActivateArrayGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.ptr.add(i));
                }
                CoTaskMemFree(Some(self.ptr as *const _));
            }
        }
    }
}

pub struct HardwareH264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    staging_tex: Option<ID3D11Texture2D>,
    d3d_context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    provides_samples: bool,
    output_buf_size: u32,
    reusable_in_samples: [Option<IMFSample>; 2],
    reusable_staging_bufs: [Option<IMFMediaBuffer>; 2],
    in_ring_idx: usize,
    reusable_out_sample: Option<IMFSample>,
    reusable_out_buf: Option<IMFMediaBuffer>,
    pending_need_input: u32,
    need_input_timeouts: u32,
    output_errors_logged: u32,
    fatal_output_error: bool,
    pub using_dxgi: bool,
    pub friendly_name: String,
    frame_duration_100ns: i64,
}

impl HardwareH264Encoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        allow_dxgi: bool,
    ) -> Result<Self> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut errors: Vec<String> = Vec::new();

        // Stage 1: LUID-matched hardware MFT enumeration via MFTEnum2 (when using DXGI)
        if allow_dxgi {
            let adapter_luid_opt = d3d_device
                .cast::<IDXGIDevice>()
                .ok()
                .and_then(|d| unsafe { d.GetAdapter().ok() })
                .and_then(|a| unsafe { a.GetDesc().ok() })
                .map(|d| d.AdapterLuid);

            if let Some(luid) = adapter_luid_opt {
                let mut attrs_opt: Option<IMFAttributes> = None;
                if unsafe { MFCreateAttributes(&mut attrs_opt, 1) }.is_ok() {
                    if let Some(attrs) = attrs_opt {
                        let mut luid_bytes = [0u8; 8];
                        luid_bytes[0..4].copy_from_slice(&luid.LowPart.to_le_bytes());
                        luid_bytes[4..8].copy_from_slice(&luid.HighPart.to_le_bytes());
                        if unsafe { attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid_bytes) }.is_ok() {
                            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
                            let mut count: u32 = 0;
                            match unsafe {
                                MFTEnum2(
                                    MFT_CATEGORY_VIDEO_ENCODER,
                                    MFT_ENUM_FLAG_HARDWARE
                                        | MFT_ENUM_FLAG_ASYNCMFT
                                        | MFT_ENUM_FLAG_SORTANDFILTER,
                                    None,
                                    Some(&out_info),
                                    &attrs,
                                    &mut activates_ptr,
                                    &mut count,
                                )
                            } {
                                Ok(()) if count > 0 && !activates_ptr.is_null() => {
                                    let _guard = ActivateArrayGuard {
                                        ptr: activates_ptr,
                                        count: count as usize,
                                    };
                                    let activates = unsafe {
                                        std::slice::from_raw_parts(activates_ptr, count as usize)
                                    };
                                    if let Some(enc) = try_candidates(
                                        "MFTEnum2(LUID)",
                                        activates,
                                        d3d_device,
                                        d3d_context,
                                        width,
                                        height,
                                        fps,
                                        bitrate_kbps,
                                        true,
                                        &mut errors,
                                    ) {
                                        return Ok(enc);
                                    }
                                }
                                Ok(()) => {
                                    tracing::warn!(
                                        "MFTEnum2(LUID={:08x}:{:08x}) returned 0 hardware H.264 MFTs",
                                        luid.HighPart,
                                        luid.LowPart
                                    );
                                    if !activates_ptr.is_null() {
                                        unsafe { CoTaskMemFree(Some(activates_ptr as *const _)) };
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("MFTEnum2(LUID) failed: {e}");
                                }
                            }
                        }
                    }
                }
            }
        }

        // Stage 2: Hardware MFTs via MFTEnumEx
        if allow_dxgi {
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            if unsafe {
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                    None,
                    Some(&out_info),
                    &mut activates_ptr,
                    &mut count,
                )
            }
            .is_ok()
                && count > 0
                && !activates_ptr.is_null()
            {
                let _guard = ActivateArrayGuard {
                    ptr: activates_ptr,
                    count: count as usize,
                };
                let activates = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
                if let Some(enc) = try_candidates(
                    "MFTEnumEx(HW)",
                    activates,
                    d3d_device,
                    d3d_context,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    true,
                    &mut errors,
                ) {
                    return Ok(enc);
                }
            } else if !activates_ptr.is_null() {
                unsafe { CoTaskMemFree(Some(activates_ptr as *const _)) };
            }
        }

        // Stage 3: CPU-staging fallback (sync/software H.264 MFT, e.g. built-in Windows H264 Encoder MFT)
        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .context("MFTEnumEx(SYNC) failed for H.264 encoders")?;
        }

        if count == 0 || activates_ptr.is_null() {
            if !activates_ptr.is_null() {
                unsafe { CoTaskMemFree(Some(activates_ptr as *const _)) };
            }
            if errors.is_empty() {
                bail!("No H.264 encoder MFT found");
            }
            bail!("All H.264 encoders failed: {}", errors.join(" | "));
        }

        let _activates_guard = ActivateArrayGuard {
            ptr: activates_ptr,
            count: count as usize,
        };
        let activates = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
        if let Some(enc) = try_candidates(
            "MFTEnumEx(SW-Staging)",
            activates,
            d3d_device,
            d3d_context,
            width,
            height,
            fps,
            bitrate_kbps,
            false,
            &mut errors,
        ) {
            return Ok(enc);
        }

        bail!("All H.264 encoders failed: {}", errors.join(" | "));
    }

    pub fn had_fatal_output_error(&self) -> bool {
        self.fatal_output_error
    }

    pub fn set_bitrate_kbps(&mut self, new_bitrate_kbps: u32) -> Result<()> {
        let codec_api = self
            .mft
            .cast::<ICodecAPI>()
            .context("MFT does not expose ICodecAPI for bitrate reconfigure")?;
        let bps = new_bitrate_kbps.max(300) * 1000;
        let vbv_bytes = bps / 8;
        unsafe {
            let v_bitrate = VARIANT::from(bps);
            codec_api
                .SetValue(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, &v_bitrate)
                .context("ICodecAPI mean bitrate update failed")?;
            let v_vbv = VARIANT::from(vbv_bytes);
            let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_BUFFER_SIZE, &v_vbv);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn init_from_activate(
        activate: &IMFActivate,
        chosen_name: String,
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        use_dxgi: bool,
    ) -> Result<Self> {
        let mft: IMFTransform = unsafe {
            activate
                .ActivateObject()
                .with_context(|| format!("Failed to activate {chosen_name}"))?
        };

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

        // Bind D3D11 Device Manager only in zero-copy DXGI mode
        let dxgi_manager = if use_dxgi {
            let mut reset_token: u32 = 0;
            let mut dxgi_mgr_opt: Option<IMFDXGIDeviceManager> = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr_opt)
                    .context("MFCreateDXGIDeviceManager failed")?;
            }
            let mgr = dxgi_mgr_opt.ok_or_else(|| anyhow!("DXGI device manager returned null"))?;
            unsafe {
                mgr.ResetDevice(d3d_device, reset_token)
                    .context("IMFDXGIDeviceManager::ResetDevice failed")?;
                let mgr_unk: windows::core::IUnknown = mgr.cast()?;
                if let Err(e) =
                    mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_unk.as_raw() as usize)
                {
                    tracing::warn!("{chosen_name}: MFT_MESSAGE_SET_D3D_MANAGER failed: {e}");
                } else {
                    tracing::info!("{chosen_name}: MFT_MESSAGE_SET_D3D_MANAGER succeeded");
                }
            }
            Some(mgr)
        } else {
            None
        };

        let staging_tex = if !use_dxgi {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d_device
                    .CreateTexture2D(&desc, None, Some(&mut st_opt))
                    .context("Failed to create NV12 CPU staging texture")?;
            }
            Some(st_opt.ok_or_else(|| anyhow!("NV12 staging texture was null"))?)
        } else {
            None
        };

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
                .context("SetOutputType(H.264) failed")?;
        }

        // Input Media Type: NV12 with explicit stride
        let in_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_ratio)?;
            in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType(NV12) failed")?;
        }

        // Configure CBR + 2-second Keyframe Interval + 0 B-frames + High-Motion Quality AFTER type negotiation
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            unsafe {
                let v_cbr = VARIANT::from(E_AVENC_RATE_CONTROL_CBR);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE, &v_cbr);
                let v_bitrate = VARIANT::from(bitrate_kbps * 1000);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, &v_bitrate);
                let v_gop = VARIANT::from(fps * 2);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_MPV_GOP_SIZE, &v_gop);
                let v_bframes = VARIANT::from(0u32);
                let _ = codec_api.SetValue(&CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT, &v_bframes);
                let v_lowlat = VARIANT::from(false);
                let low_lat_ok = codec_api
                    .SetValue(&CODECAPI_AVENC_COMMON_LOW_LATENCY, &v_lowlat)
                    .is_ok();
                let v_cabac = VARIANT::from(true);
                let cabac_ok = codec_api
                    .SetValue(&CODECAPI_AVENC_H264_CABAC_ENABLE, &v_cabac)
                    .is_ok();
                let v_qvs = VARIANT::from(85u32);
                let qvs_ok = codec_api
                    .SetValue(&CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED, &v_qvs)
                    .is_ok();
                let vbv_bytes = ((bitrate_kbps as u64 * 1000 / 8) * 2).min(u32::MAX as u64) as u32;
                let v_vbv = VARIANT::from(vbv_bytes);
                let vbv_ok = codec_api
                    .SetValue(&CODECAPI_AVENC_COMMON_BUFFER_SIZE, &v_vbv)
                    .is_ok();
                tracing::info!(
                    "{chosen_name}: ICodecAPI quality knobs: low_lat=false(ok={low_lat_ok}), cabac=true(ok={cabac_ok}), qvs=85(ok={qvs_ok}), vbv_bytes={vbv_bytes}(ok={vbv_ok}), bitrate={}kbps",
                    bitrate_kbps
                );
            }
        }

        let out_stream_info = unsafe { mft.GetOutputStreamInfo(0)? };
        let provides_samples =
            (out_stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buf_size = out_stream_info.cbSize.max(512 * 1024);

        let reusable_in_samples = [
            Some(unsafe { MFCreateSample()? }),
            Some(unsafe { MFCreateSample()? }),
        ];
        let reusable_staging_bufs = if !use_dxgi {
            let nv12_bytes = ((width as usize * height as usize * 3) / 2) as u32;
            let b0: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(nv12_bytes)? };
            let b1: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(nv12_bytes)? };
            unsafe {
                if let Some(ref s0) = reusable_in_samples[0] {
                    s0.AddBuffer(&b0)?;
                }
                if let Some(ref s1) = reusable_in_samples[1] {
                    s1.AddBuffer(&b1)?;
                }
            }
            [Some(b0), Some(b1)]
        } else {
            [None, None]
        };

        let (reusable_out_sample, reusable_out_buf) = if !provides_samples {
            let s: IMFSample = unsafe { MFCreateSample()? };
            let b: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(output_buf_size)? };
            unsafe {
                s.AddBuffer(&b)?;
            }
            (Some(s), Some(b))
        } else {
            (None, None)
        };

        tracing::info!(
            "{chosen_name}: is_async={is_async}, use_dxgi={use_dxgi}, provides_samples={provides_samples}, out_buf_size={output_buf_size}"
        );

        unsafe {
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            mft,
            event_gen,
            _dxgi_manager: dxgi_manager,
            staging_tex,
            d3d_context: d3d_context.clone(),
            width,
            height,
            provides_samples,
            output_buf_size,
            reusable_in_samples,
            reusable_staging_bufs,
            in_ring_idx: 0,
            reusable_out_sample,
            reusable_out_buf,
            pending_need_input: 0,
            need_input_timeouts: 0,
            output_errors_logged: 0,
            fatal_output_error: false,
            using_dxgi: use_dxgi,
            friendly_name: if use_dxgi {
                chosen_name
            } else {
                format!("{chosen_name} (Staging)")
            },
            frame_duration_100ns: 10_000_000 / (fps.max(1) as i64),
        })
    }

    /// Query `MF_MT_MPEG_SEQUENCE_HEADER` (SPS/PPS Annex-B blob) from the current output media type.
    pub fn sequence_header_annex_b(&self) -> Option<Vec<u8>> {
        let out_type = unsafe { self.mft.GetOutputCurrentType(0).ok()? };
        let len = unsafe { out_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? } as usize;
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        let mut copied: u32 = 0;
        unsafe {
            out_type
                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut copied))
                .ok()?;
        }
        buf.truncate(copied as usize);
        if buf.is_empty() {
            None
        } else {
            Some(buf)
        }
    }

    /// Submit an NV12 texture (via zero-copy DXGI or reusable CPU staging ring) and drain ready Annex-B H.264 packets.
    pub fn encode_texture(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        timestamp_ms: u64,
        force_idr: bool,
        stop: &AtomicBool,
    ) -> Result<Vec<(Vec<u8>, u32)>> {
        if force_idr {
            if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                let v_force = VARIANT::from(1u32);
                unsafe {
                    let _ = codec_api.SetValue(&CODECAPI_AVENC_VIDEO_FORCE_KEYFRAME, &v_force);
                }
            }
        }

        let slot = self.in_ring_idx;
        self.in_ring_idx = (slot + 1) & 1;

        let sample: IMFSample = if let Some(ref s) = self.reusable_in_samples[slot] {
            s.clone()
        } else {
            let s: IMFSample = unsafe { MFCreateSample()? };
            self.reusable_in_samples[slot] = Some(s.clone());
            s
        };

        if let Some(ref staging) = self.staging_tex {
            unsafe {
                self.d3d_context.CopyResource(staging, nv12_texture);
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.d3d_context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("Failed to map NV12 staging texture")?;
            }
            let w = self.width as usize;
            let h = self.height as usize;
            let total_bytes = (w * h * 3) / 2;
            let mem_buf: IMFMediaBuffer = if let Some(ref b) = self.reusable_staging_bufs[slot] {
                b.clone()
            } else {
                let b: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(total_bytes as u32)? };
                unsafe {
                    sample.RemoveAllBuffers()?;
                    sample.AddBuffer(&b)?;
                }
                self.reusable_staging_bufs[slot] = Some(b.clone());
                b
            };
            let copy_res = unsafe {
                let mut dst: *mut u8 = std::ptr::null_mut();
                mem_buf.Lock(&mut dst, None, None).and_then(|()| {
                    let src_base = mapped.pData as *const u8;
                    let src_pitch = mapped.RowPitch as usize;
                    if src_pitch == w {
                        std::ptr::copy_nonoverlapping(src_base, dst, total_bytes);
                    } else {
                        // Y plane
                        for row in 0..h {
                            std::ptr::copy_nonoverlapping(
                                src_base.add(row * src_pitch),
                                dst.add(row * w),
                                w,
                            );
                        }
                        // UV interleaved plane
                        let uv_src = src_base.add(h * src_pitch);
                        let uv_dst = dst.add(h * w);
                        for row in 0..(h / 2) {
                            std::ptr::copy_nonoverlapping(
                                uv_src.add(row * src_pitch),
                                uv_dst.add(row * w),
                                w,
                            );
                        }
                    }
                    let _ = mem_buf.Unlock();
                    mem_buf.SetCurrentLength(total_bytes as u32)
                })
            };
            unsafe {
                self.d3d_context.Unmap(staging, 0);
            }
            copy_res?;
        } else {
            let dxgi_buf: IMFMediaBuffer = unsafe {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)
                    .context("MFCreateDXGISurfaceBuffer failed")?
            };
            if let Ok(buf_2d) = dxgi_buf.cast::<IMF2DBuffer>() {
                if let Ok(contig_len) = unsafe { buf_2d.GetContiguousLength() } {
                    unsafe {
                        dxgi_buf.SetCurrentLength(contig_len)?;
                    }
                }
            }
            unsafe {
                sample.RemoveAllBuffers()?;
                sample.AddBuffer(&dxgi_buf)?;
            }
        }

        unsafe {
            sample.SetSampleTime((timestamp_ms as i64) * 10_000)?;
            sample.SetSampleDuration(self.frame_duration_100ns)?;
        }

        if self.event_gen.is_some() {
            let mut packets = Vec::new();
            self.poll_async_events(&mut packets, false, stop)?;
            if self.pending_need_input == 0 && !stop.load(Ordering::Relaxed) {
                self.poll_async_events(&mut packets, true, stop)?;
            }
            if self.pending_need_input > 0 && !stop.load(Ordering::Relaxed) {
                self.pending_need_input -= 1;
                unsafe {
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
            } else if !stop.load(Ordering::Relaxed) && self.need_input_timeouts < 3 {
                self.need_input_timeouts += 1;
                tracing::warn!(
                    "{}: async MFT did not emit METransformNeedInput within 20ms (occurrence #{})",
                    self.friendly_name,
                    self.need_input_timeouts
                );
            }
            self.poll_async_events(&mut packets, false, stop)?;
            Ok(packets)
        } else {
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
        wait_for_input: bool,
        stop: &AtomicBool,
    ) -> Result<()> {
        let Some(eg) = self.event_gen.clone() else {
            return Ok(());
        };

        let deadline = Instant::now() + Duration::from_millis(20);
        loop {
            let mut drained_any = false;
            loop {
                let ev = match unsafe {
                    eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(
                        MF_EVENT_FLAG_NO_WAIT.0 as u32,
                    ))
                } {
                    Ok(e) => e,
                    Err(_) => break,
                };
                drained_any = true;

                let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                let ev_status = unsafe { ev.GetStatus() };
                if ev_type == ME_ERROR || ev_status.is_err() {
                    tracing::error!(
                        "{}: async MFT event error type={ev_type}, status={ev_status:?}",
                        self.friendly_name
                    );
                    self.fatal_output_error = true;
                }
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

            if !wait_for_input
                || self.pending_need_input > 0
                || self.fatal_output_error
                || stop.load(Ordering::Relaxed)
                || Instant::now() >= deadline
            {
                break;
            }

            if !drained_any {
                // Blocking GetEvent(0) wakes immediately on MFT event without 500us timer oversleep
                if let Ok(ev) = unsafe { eg.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
                    let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                    let ev_status = unsafe { ev.GetStatus() };
                    if ev_type == ME_ERROR || ev_status.is_err() {
                        tracing::error!(
                            "{}: async MFT event error type={ev_type}, status={ev_status:?}",
                            self.friendly_name
                        );
                        self.fatal_output_error = true;
                    }
                    match ev_type {
                        ME_TRANSFORM_NEED_INPUT => self.pending_need_input += 1,
                        ME_TRANSFORM_HAVE_OUTPUT => {
                            if let Some(pkt) = self.read_one_output()? {
                                packets.push(pkt);
                            }
                        }
                        _ => {}
                    }
                } else {
                    break;
                }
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
        for attempt in 0..2 {
            let sample_opt = if self.provides_samples {
                None
            } else {
                if let Some(ref b) = self.reusable_out_buf {
                    unsafe {
                        let _ = b.SetCurrentLength(0);
                    }
                }
                if let Some(ref s) = self.reusable_out_sample {
                    Some(s.clone())
                } else {
                    let s: IMFSample = unsafe { MFCreateSample()? };
                    let b: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(self.output_buf_size)? };
                    unsafe {
                        s.AddBuffer(&b)?;
                    }
                    self.reusable_out_buf = Some(b);
                    self.reusable_out_sample = Some(s.clone());
                    Some(s)
                }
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

            if let Err(err) = hr {
                if attempt == 0 && err.code().0 == MF_E_TRANSFORM_STREAM_CHANGE {
                    tracing::info!("H.264 MFT signaled stream change; renegotiating output type");
                    let new_type = unsafe { self.mft.GetOutputAvailableType(0, 0)? };
                    unsafe {
                        self.mft.SetOutputType(0, &new_type, 0)?;
                        let info = self.mft.GetOutputStreamInfo(0)?;
                        self.provides_samples =
                            (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                        self.output_buf_size = info.cbSize.max(512 * 1024);
                        self.reusable_out_sample = None;
                        self.reusable_out_buf = None;
                    }
                    continue;
                }
                if err.code().0 == E_UNEXPECTED {
                    self.fatal_output_error = true;
                }
                if err.code().0 != MF_E_TRANSFORM_NEED_MORE_INPUT && self.output_errors_logged < 5 {
                    self.output_errors_logged += 1;
                    tracing::warn!(
                        "{}: ProcessOutput returned error: {err} (occurrence #{})",
                        self.friendly_name,
                        self.output_errors_logged
                    );
                }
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
            return Ok(None);
        }
        Ok(None)
    }
}

impl Drop for HardwareH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        self.reusable_in_samples = [None, None];
        self.reusable_staging_bufs = [None, None];
        self.reusable_out_sample = None;
        self.reusable_out_buf = None;
        self.event_gen = None;
        self.staging_tex = None;
        self._dxgi_manager = None;
        if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
            unsafe {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_candidates(
    stage: &str,
    activates: &[Option<IMFActivate>],
    d3d_device: &ID3D11Device,
    d3d_context: &ID3D11DeviceContext,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    use_dxgi: bool,
    errors: &mut Vec<String>,
) -> Option<HardwareH264Encoder> {
    let mut candidates: Vec<(usize, String)> = Vec::new();
    for (i, act_opt) in activates.iter().enumerate() {
        if let Some(act) = act_opt {
            let name = read_friendly_name(act);
            tracing::info!("{stage} candidate H.264 MFT[{i}]: {name}");
            candidates.push((i, name));
        }
    }

    candidates.sort_by_key(|(_, name)| !name.to_ascii_lowercase().contains("nvidia"));

    for (idx, name) in candidates {
        let Some(act) = activates[idx].as_ref() else {
            continue;
        };
        match HardwareH264Encoder::init_from_activate(
            act,
            name.clone(),
            d3d_device,
            d3d_context,
            width,
            height,
            fps,
            bitrate_kbps,
            use_dxgi,
        ) {
            Ok(enc) => {
                tracing::info!("{stage} activated H.264 MFT: {name}");
                return Some(enc);
            }
            Err(e) => {
                tracing::warn!("{stage} H.264 MFT '{name}' failed: {e:#}");
                errors.push(format!("{stage}/{name}: {e:#}"));
            }
        }
    }
    None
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
