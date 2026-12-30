//! Native zero-copy NVIDIA NVENC D3D11 hardware H.264 encoder.
//!
//! Dynamically loads `nvEncodeAPI64.dll` via Win32 `LoadLibraryW` and opens a pure
//! Direct3D 11 (`NV_ENC_DEVICE_TYPE_DIRECTX`) encode session — ZERO CUDA context,
//! minimal VRAM (~30–40 MB), and dedicated fixed-function NVENC ASIC execution
//! so 3D games and local LLMs keep 100% of the GPU's CUDA/Tensor Cores.

use crate::platform::nvenc_abi::{
    parse_api_override, EncoderOverloadGuard, NvencVersionProfile,
};
use crate::platform::nvenc_ffi::*;
use crate::protocol::flv;
use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use std::ffi::c_void;
use std::time::Instant;
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type FnGetMaxSupportedVersion = unsafe extern "C" fn(*mut u32) -> NVENCSTATUS;
type FnCreateInstance = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;

const NVENC_OK: NVENCSTATUS = _NVENCSTATUS::NV_ENC_SUCCESS;

pub struct NvencD3d11Encoder {
    dll: HMODULE,
    api: NV_ENCODE_API_FUNCTION_LIST,
    profile: NvencVersionProfile,
    session: *mut c_void,
    bitstream_buf: *mut c_void,
    registered: Vec<(usize, *mut c_void)>,
    init_params: NV_ENC_INITIALIZE_PARAMS,
    encode_config: NV_ENC_CONFIG,
    overload_guard: EncoderOverloadGuard,
    width: u32,
    height: u32,
    frame_duration_ms: u64,
    pub friendly_name: String,
}

unsafe impl Send for NvencD3d11Encoder {}

impl NvencD3d11Encoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        let dll = unsafe { LoadLibraryW(w!("nvEncodeAPI64.dll")) }
            .context("Failed to load nvEncodeAPI64.dll (NVIDIA driver required)")?;

        let init = (|| -> Result<Self> {
            let max_ver_proc = unsafe { GetProcAddress(dll, s!("NvEncodeAPIGetMaxSupportedVersion")) }
                .ok_or_else(|| anyhow!("Missing NvEncodeAPIGetMaxSupportedVersion in nvEncodeAPI64.dll"))?;
            let create_inst_proc = unsafe { GetProcAddress(dll, s!("NvEncodeAPICreateInstance")) }
                .ok_or_else(|| anyhow!("Missing NvEncodeAPICreateInstance in nvEncodeAPI64.dll"))?;

            let get_max_ver: FnGetMaxSupportedVersion =
                unsafe { std::mem::transmute(max_ver_proc) };
            let create_instance: FnCreateInstance =
                unsafe { std::mem::transmute(create_inst_proc) };

            let mut max_ver: u32 = 0;
            let st = unsafe { get_max_ver(&mut max_ver) };
            if st != NVENC_OK {
                bail!("NvEncodeAPIGetMaxSupportedVersion failed: {st:?}");
            }
            let max_major = max_ver >> 4;
            let max_minor = max_ver & 0xF;
            let env_cap = std::env::var("NULKAST_MAX_NVENC_API")
                .ok()
                .and_then(|v| parse_api_override(&v));
            let profile = NvencVersionProfile::negotiate(max_ver, env_cap)?;
            tracing::info!(
                "NVIDIA NVENC driver max supported API version: {max_major}.{max_minor} (using {}.{})",
                profile.major,
                profile.minor
            );

            let mut api: NV_ENCODE_API_FUNCTION_LIST =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            api.version = profile.fn_list_ver;
            let st = unsafe { create_instance(&mut api) };
            if st != NVENC_OK {
                bail!("NvEncodeAPICreateInstance failed: {st:?}");
            }

            let open_session = api
                .nvEncOpenEncodeSessionEx
                .ok_or_else(|| anyhow!("nvEncOpenEncodeSessionEx is null"))?;

            let mut session_params: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            session_params.version = profile.open_session_ver;
            session_params.deviceType = _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
            session_params.device = d3d_device.as_raw();
            session_params.apiVersion = profile.api_version;

            let mut session: *mut c_void = std::ptr::null_mut();
            let st = unsafe { open_session(&mut session_params, &mut session) };
            if st != NVENC_OK || session.is_null() {
                bail!("nvEncOpenEncodeSessionEx(D3D11) failed: {st:?}");
            }

            let finish_with_session = (|| -> Result<Self> {
                let get_preset = api
                    .nvEncGetEncodePresetConfigEx
                    .ok_or_else(|| anyhow!("nvEncGetEncodePresetConfigEx is null"))?;

                let mut preset_cfg: NV_ENC_PRESET_CONFIG =
                    unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                preset_cfg.version = profile.preset_config_ver;
                preset_cfg.presetCfg.version = profile.config_ver;

                let st = unsafe {
                    get_preset(
                        session,
                        NV_ENC_CODEC_H264_GUID,
                        NV_ENC_PRESET_P5_GUID,
                        NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY,
                        &mut preset_cfg,
                    )
                };
                if st != NVENC_OK {
                    bail!("nvEncGetEncodePresetConfigEx(P5 HQ) failed: {st:?}");
                }

                let fps = fps.max(1);
                let gop = fps * 2;
                let bitrate_bps = bitrate_kbps * 1000;

                let mut encode_config = preset_cfg.presetCfg;
                encode_config.version = profile.config_ver;
                encode_config.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
                encode_config.gopLength = gop;
                // 0 B-frames keeps PTS == DTS so FLV cts=0 stays 100% glitch-free
                encode_config.frameIntervalP = 1;

                encode_config.rcParams.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
                encode_config.rcParams.averageBitRate = bitrate_bps;
                encode_config.rcParams.maxBitRate = bitrate_bps;
                encode_config.rcParams.vbvBufferSize = bitrate_bps / 2;   // 0.5s VBV buffer caps IDR bursts below Twitch's 8000kbps limit
                encode_config.rcParams.vbvInitialDelay = bitrate_bps / 2; // full 0.5s initial VBV fill
                encode_config.rcParams.multiPass =
                    _NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
                encode_config.rcParams.set_strictGOPTarget(1);
                encode_config.rcParams.set_enableAQ(1);
                encode_config.rcParams.set_aqStrength(8);
                // Smooth IDR keyframe bursts (OBS/FFmpeg streaming standard) so CBR stays locked
                encode_config.rcParams.lowDelayKeyFrameScale = 2;
                // Keep zero lookahead / zero temporal AQ to minimize VRAM & shader contention
                encode_config.rcParams.set_enableTemporalAQ(0);
                encode_config.rcParams.set_enableLookahead(0);

                unsafe {
                    let h264 = &mut encode_config.encodeCodecConfig.h264Config;
                    h264.idrPeriod = gop;
                    h264.set_repeatSPSPPS(1);
                    h264.entropyCodingMode =
                        _NV_ENC_H264_ENTROPY_CODING_MODE::NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
                    h264.chromaFormatIDC = 1; // 4:2:0
                }

                let init_enc = api
                    .nvEncInitializeEncoder
                    .ok_or_else(|| anyhow!("nvEncInitializeEncoder is null"))?;

                let mut init_params: NV_ENC_INITIALIZE_PARAMS =
                    unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                init_params.version = profile.init_params_ver;
                init_params.encodeGUID = NV_ENC_CODEC_H264_GUID;
                init_params.presetGUID = NV_ENC_PRESET_P5_GUID;
                init_params.tuningInfo = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY;
                init_params.encodeWidth = width;
                init_params.encodeHeight = height;
                init_params.darWidth = width;
                init_params.darHeight = height;
                init_params.frameRateNum = fps;
                init_params.frameRateDen = 1;
                init_params.enablePTD = 1;
                init_params.encodeConfig = &mut encode_config;
                init_params.maxEncodeWidth = width;
                init_params.maxEncodeHeight = height;

                let st = unsafe { init_enc(session, &mut init_params) };
                if st != NVENC_OK {
                    bail!("nvEncInitializeEncoder(D3D11 P5 HQ) failed: {st:?}");
                }

                let create_bs = api
                    .nvEncCreateBitstreamBuffer
                    .ok_or_else(|| anyhow!("nvEncCreateBitstreamBuffer is null"))?;
                let mut bs_params: NV_ENC_CREATE_BITSTREAM_BUFFER =
                    unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                bs_params.version = profile.create_bs_ver;
                let st = unsafe { create_bs(session, &mut bs_params) };
                if st != NVENC_OK || bs_params.bitstreamBuffer.is_null() {
                    bail!("nvEncCreateBitstreamBuffer failed: {st:?}");
                }

                tracing::info!(
                    "NVIDIA NVENC D3D11 initialized: {}x{} @ {fps}fps, CBR={bitrate_kbps}kbps, P5 HQ, Spatial AQ=8, 2-Pass QRes, 0 B-frames, 0 CUDA",
                    width,
                    height
                );

                Ok(Self {
                    dll,
                    api,
                    profile,
                    session,
                    bitstream_buf: bs_params.bitstreamBuffer,
                    registered: Vec::with_capacity(4),
                    init_params,
                    encode_config,
                    overload_guard: EncoderOverloadGuard::new(fps),
                    width,
                    height,
                    frame_duration_ms: (1000 / fps) as u64,
                    friendly_name: "NVIDIA NVENC D3D11 (P5 HQ + Spatial AQ + 2-Pass)".to_string(),
                })
            })();

            if finish_with_session.is_err() {
                if let Some(destroy) = api.nvEncDestroyEncoder {
                    unsafe {
                        let _ = destroy(session);
                    }
                }
            }
            finish_with_session
        })();

        if init.is_err() {
            unsafe {
                let _ = FreeLibrary(dll);
            }
        }
        init
    }

    pub fn set_bitrate_kbps(&mut self, new_bitrate_kbps: u32) -> Result<()> {
        let reconf = self
            .api
            .nvEncReconfigureEncoder
            .ok_or_else(|| anyhow!("nvEncReconfigureEncoder is null"))?;

        let new_bps = new_bitrate_kbps.max(300) * 1000;
        self.encode_config.rcParams.averageBitRate = new_bps;
        self.encode_config.rcParams.maxBitRate = new_bps;
        self.encode_config.rcParams.vbvBufferSize = new_bps / 2;
        self.encode_config.rcParams.vbvInitialDelay = new_bps / 2;

        let mut reconf_params: NV_ENC_RECONFIGURE_PARAMS =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        reconf_params.version = self.profile.reconf_params_ver;
        reconf_params.reInitEncodeParams = self.init_params;
        reconf_params.reInitEncodeParams.encodeConfig = &mut self.encode_config;

        let st = unsafe { reconf(self.session, &mut reconf_params) };
        if st != NVENC_OK {
            bail!("nvEncReconfigureEncoder({new_bitrate_kbps}kbps) failed: {st:?}");
        }
        Ok(())
    }

    fn step_down_to_p4(&mut self, avg_ms: f64) -> bool {
        let Some(reconf) = self.api.nvEncReconfigureEncoder else {
            return false;
        };
        let prev_preset = self.init_params.presetGUID;
        self.init_params.presetGUID = NV_ENC_PRESET_P4_GUID;
        let mut reconf_params: NV_ENC_RECONFIGURE_PARAMS =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        reconf_params.version = self.profile.reconf_params_ver;
        reconf_params.reInitEncodeParams = self.init_params;
        reconf_params.reInitEncodeParams.encodeConfig = &mut self.encode_config;

        let st = unsafe { reconf(self.session, &mut reconf_params) };
        if st == NVENC_OK {
            self.friendly_name =
                "NVIDIA NVENC D3D11 (P4 Auto-Balanced + Spatial AQ + 2-Pass)".to_string();
            tracing::warn!(
                "NVENC overload guard triggered (avg_enc={avg_ms:.1}ms): stepped preset P5 -> P4"
            );
            true
        } else {
            self.init_params.presetGUID = prev_preset;
            tracing::warn!("NVENC overload P5 -> P4 reconfigure failed: {st:?}");
            false
        }
    }

    pub fn sequence_header_annex_b(&self) -> Option<Vec<u8>> {
        let get_seq = self.api.nvEncGetSequenceParams?;
        let mut sps_pps = vec![0u8; 1024];
        let mut out_size: u32 = 0;
        let mut payload: NV_ENC_SEQUENCE_PARAM_PAYLOAD =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        payload.version = self.profile.seq_param_ver;
        payload.inBufferSize = sps_pps.len() as u32;
        payload.spsppsBuffer = sps_pps.as_mut_ptr() as *mut c_void;
        payload.outSPSPPSPayloadSize = &mut out_size;
        let st = unsafe { get_seq(self.session, &mut payload) };
        if st == NVENC_OK && out_size > 0 {
            sps_pps.truncate(out_size as usize);
            Some(sps_pps)
        } else {
            None
        }
    }

    fn get_or_register_texture(&mut self, tex: &ID3D11Texture2D) -> Result<*mut c_void> {
        let key = tex.as_raw() as usize;
        if let Some((_, reg)) = self.registered.iter().find(|(k, _)| *k == key) {
            return Ok(*reg);
        }
        let register = self
            .api
            .nvEncRegisterResource
            .ok_or_else(|| anyhow!("nvEncRegisterResource is null"))?;

        let mut reg_params: NV_ENC_REGISTER_RESOURCE =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        reg_params.version = self.profile.reg_resource_ver;
        reg_params.resourceType = _NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg_params.width = self.width;
        reg_params.height = self.height;
        reg_params.pitch = 0;
        reg_params.subResourceIndex = 0;
        reg_params.resourceToRegister = tex.as_raw();
        reg_params.bufferFormat = _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
        reg_params.bufferUsage = _NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE;

        let st = unsafe { register(self.session, &mut reg_params) };
        if st != NVENC_OK || reg_params.registeredResource.is_null() {
            bail!("nvEncRegisterResource(D3D11 NV12) failed: {st:?}");
        }
        self.registered.push((key, reg_params.registeredResource));
        Ok(reg_params.registeredResource)
    }

    /// Encode a D3D11 NV12 texture directly into FLV AVC NALU tag(s) (`Bytes`).
    /// Returns `(discovered_inband_seq_hdr, friendly_name_changed)`.
    pub fn encode_into_flv(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        timestamp_ms: u64,
        force_idr: bool,
        need_seq_hdr: bool,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
    ) -> Result<(Option<Bytes>, bool)> {
        let registered = self.get_or_register_texture(nv12_texture)?;
        let map_fn = self
            .api
            .nvEncMapInputResource
            .ok_or_else(|| anyhow!("nvEncMapInputResource is null"))?;
        let unmap_fn = self
            .api
            .nvEncUnmapInputResource
            .ok_or_else(|| anyhow!("nvEncUnmapInputResource is null"))?;
        let encode_fn = self
            .api
            .nvEncEncodePicture
            .ok_or_else(|| anyhow!("nvEncEncodePicture is null"))?;
        let lock_fn = self
            .api
            .nvEncLockBitstream
            .ok_or_else(|| anyhow!("nvEncLockBitstream is null"))?;
        let unlock_fn = self
            .api
            .nvEncUnlockBitstream
            .ok_or_else(|| anyhow!("nvEncUnlockBitstream is null"))?;

        let mut map_params: NV_ENC_MAP_INPUT_RESOURCE =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        map_params.version = self.profile.map_resource_ver;
        map_params.registeredResource = registered;
        let st = unsafe { map_fn(self.session, &mut map_params) };
        if st != NVENC_OK || map_params.mappedResource.is_null() {
            bail!("nvEncMapInputResource failed: {st:?}");
        }
        let mapped = map_params.mappedResource;

        let hw_t0 = Instant::now();
        let mut discovered_hdr: Option<Bytes> = None;
        let result = (|| -> Result<()> {
            let mut pic_params: NV_ENC_PIC_PARAMS =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            pic_params.version = self.profile.pic_params_ver;
            pic_params.inputWidth = self.width;
            pic_params.inputHeight = self.height;
            pic_params.inputPitch = 0;
            pic_params.inputBuffer = mapped;
            pic_params.outputBitstream = self.bitstream_buf;
            pic_params.bufferFmt = _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
            pic_params.pictureStruct = _NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
            pic_params.inputTimeStamp = timestamp_ms;
            pic_params.inputDuration = self.frame_duration_ms;
            if force_idr {
                pic_params.encodePicFlags = (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32)
                    | (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32);
            }

            let st = unsafe { encode_fn(self.session, &mut pic_params) };
            if st != NVENC_OK {
                bail!("nvEncEncodePicture failed: {st:?}");
            }

            let mut lock_params: NV_ENC_LOCK_BITSTREAM =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            lock_params.version = self.profile.lock_bs_ver;
            lock_params.outputBitstream = self.bitstream_buf;
            let st = unsafe { lock_fn(self.session, &mut lock_params) };
            if st != NVENC_OK {
                bail!("nvEncLockBitstream failed: {st:?}");
            }

            let ts = lock_params.outputTimeStamp as u32;
            let avg_qp = lock_params.frameAvgQP;
            if !lock_params.bitstreamBufferPtr.is_null() && lock_params.bitstreamSizeInBytes > 0 {
                let slice = unsafe {
                    std::slice::from_raw_parts(
                        lock_params.bitstreamBufferPtr as *const u8,
                        lock_params.bitstreamSizeInBytes as usize,
                    )
                };
                if need_seq_hdr {
                    if let Some((sps, pps)) = flv::extract_sps_pps(slice) {
                        if let Some(hdr) = flv::build_avc_sequence_header(&sps, &pps) {
                            tracing::info!(
                                "Extracted in-band SPS/PPS from NVENC frame (sps={}B, pps={}B)",
                                sps.len(),
                                pps.len()
                            );
                            discovered_hdr = Some(Bytes::from(hdr));
                        }
                    }
                }
                if let Some((tag, is_keyframe)) = flv::build_avc_nalu_tag(slice, 0) {
                    out_tags.push((Bytes::from(tag), ts, is_keyframe, avg_qp));
                }
            }
            let _ = unsafe { unlock_fn(self.session, self.bitstream_buf) };
            Ok(())
        })();

        // Always unmap input resource even on encode/lock errors
        unsafe {
            let _ = unmap_fn(self.session, mapped);
        }
        let mut name_changed = false;
        if result.is_ok() {
            let hw_ms = hw_t0.elapsed().as_secs_f64() * 1000.0;
            if let Some(avg_ms) = self.overload_guard.record_ms(hw_ms) {
                name_changed = self.step_down_to_p4(avg_ms);
            }
        }
        result.map(|()| (discovered_hdr, name_changed))
    }
}

impl Drop for NvencD3d11Encoder {
    fn drop(&mut self) {
        if let Some(unreg) = self.api.nvEncUnregisterResource {
            for (_, reg) in self.registered.drain(..) {
                unsafe {
                    let _ = unreg(self.session, reg);
                }
            }
        }
        if !self.bitstream_buf.is_null() {
            if let Some(destroy_bs) = self.api.nvEncDestroyBitstreamBuffer {
                unsafe {
                    let _ = destroy_bs(self.session, self.bitstream_buf);
                }
            }
        }
        if !self.session.is_null() {
            if let Some(destroy_enc) = self.api.nvEncDestroyEncoder {
                unsafe {
                    let _ = destroy_enc(self.session);
                }
            }
        }
        unsafe {
            let _ = FreeLibrary(self.dll);
        }
    }
}
