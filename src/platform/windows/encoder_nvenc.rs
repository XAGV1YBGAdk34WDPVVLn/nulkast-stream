//! Native zero-copy NVIDIA NVENC D3D11 hardware H.264 encoder.
//!
//! Dynamically loads `nvEncodeAPI64.dll` via Win32 `LoadLibraryW` and opens a pure
//! Direct3D 11 (`NV_ENC_DEVICE_TYPE_DIRECTX`) encode session — ZERO CUDA context,
//! minimal VRAM (~30–40 MB), and dedicated fixed-function NVENC ASIC execution
//! so 3D games and local LLMs keep 100% of the GPU's CUDA/Tensor Cores.

use crate::platform::nvenc_abi::{
    parse_api_override, BFrameTimestampQueue, EncoderOverloadGuard, NvencVersionProfile,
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
const NVENC_NEED_MORE_INPUT: NVENCSTATUS = _NVENCSTATUS::NV_ENC_ERR_NEED_MORE_INPUT;
/// 0 B-frames in synchronous D3D11 mode keeps every 60fps tick well under 16.67ms
/// (avoiding 25-28ms 3-frame lock stalls) and delivers steady 60Hz single-frame pacing to Twitch.
const NVENC_B_FRAMES: u32 = 0;
const NVENC_SLOT_COUNT: usize = 6;

pub struct NvencD3d11Encoder {
    dll: HMODULE,
    api: NV_ENCODE_API_FUNCTION_LIST,
    profile: NvencVersionProfile,
    session: *mut c_void,
    bitstream_bufs: Vec<*mut c_void>,
    mapped_in_flight: Vec<*mut c_void>,
    to_send: usize,
    got_output: usize,
    ts_queue: BFrameTimestampQueue,
    pending_bitrate_kbps: Option<u32>,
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

                // Query GPU H.264 B-frame capability (RTX 2000-5000 support >=2; GTX 1650 TU117 returns 0)
                let b_frames = if let Some(get_caps) = api.nvEncGetEncodeCaps {
                    let mut caps_param: NV_ENC_CAPS_PARAM =
                        unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                    caps_param.version = profile.caps_param_ver;
                    caps_param.capsToQuery = _NV_ENC_CAPS::NV_ENC_CAPS_NUM_MAX_BFRAMES;
                    let mut max_b: i32 = 0;
                    let cst = unsafe {
                        get_caps(session, NV_ENC_CODEC_H264_GUID, &mut caps_param, &mut max_b)
                    };
                    if cst == NVENC_OK {
                        (max_b.max(0) as u32).min(NVENC_B_FRAMES)
                    } else {
                        NVENC_B_FRAMES
                    }
                } else {
                    NVENC_B_FRAMES
                };

                let mut encode_config = preset_cfg.presetCfg;
                encode_config.version = profile.config_ver;
                encode_config.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
                encode_config.gopLength = gop;
                // 2 B-frames (I-B-B-P, OBS Twitch standard) when supported: ~15-25% higher H.264
                // efficiency with proper monotonic DTS + non-negative FLV CTS via BFrameTimestampQueue.
                encode_config.frameIntervalP = (b_frames + 1) as i32;

                encode_config.rcParams.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
                encode_config.rcParams.averageBitRate = bitrate_bps;
                encode_config.rcParams.maxBitRate = bitrate_bps;
                // 0.75s VBV + lowDelayKeyFrameScale=2 + strictGOPTarget=0: balances smooth QP
                // on motion while capping 1s IDR bursts safely below Twitch's ~8000-8500kbps limit.
                encode_config.rcParams.vbvBufferSize = (bitrate_bps / 4) * 3;
                encode_config.rcParams.vbvInitialDelay = (bitrate_bps / 4) * 3;
                encode_config.rcParams.multiPass =
                    _NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
                encode_config.rcParams.set_strictGOPTarget(0);
                encode_config.rcParams.set_enableAQ(1);
                encode_config.rcParams.set_aqStrength(8);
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
                    h264.useBFramesAsRef =
                        _NV_ENC_BFRAME_REF_MODE::NV_ENC_BFRAME_REF_MODE_DISABLED;
                    // Signal exact BT.709 limited-range color + frame rate timing in H.264 VUI
                    let vui = &mut h264.h264VUIParameters;
                    vui.videoSignalTypePresentFlag = 1;
                    vui.videoFormat =
                        _NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
                    vui.videoFullRangeFlag = 0; // Studio/limited range (16..235)
                    vui.colourDescriptionPresentFlag = 1;
                    vui.colourPrimaries =
                        _NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                    vui.transferCharacteristics = _NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                    vui.colourMatrix =
                        _NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
                    vui.chromaSampleLocationFlag = 1;
                    vui.chromaSampleLocationTop = 0;
                    vui.chromaSampleLocationBot = 0;
                    vui.timingInfoPresentFlag = 1;
                    vui.numUnitInTicks = 1;
                    vui.timeScale = fps * 2;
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
                let mut bitstream_bufs = Vec::with_capacity(NVENC_SLOT_COUNT);
                for _ in 0..NVENC_SLOT_COUNT {
                    let mut bs_params: NV_ENC_CREATE_BITSTREAM_BUFFER =
                        unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                    bs_params.version = profile.create_bs_ver;
                    let st = unsafe { create_bs(session, &mut bs_params) };
                    if st != NVENC_OK || bs_params.bitstreamBuffer.is_null() {
                        if let Some(destroy_bs) = api.nvEncDestroyBitstreamBuffer {
                            for b in bitstream_bufs.drain(..) {
                                unsafe {
                                    let _ = destroy_bs(session, b);
                                }
                            }
                        }
                        bail!("nvEncCreateBitstreamBuffer failed: {st:?}");
                    }
                    bitstream_bufs.push(bs_params.bitstreamBuffer);
                }

                tracing::info!(
                    "NVIDIA NVENC D3D11 initialized: {}x{} @ {fps}fps, CBR={bitrate_kbps}kbps, VBV=0.75s, P5 HQ, Spatial AQ=8, 2-Pass QRes, {b_frames} B-frames, BT.709 VUI, 0 CUDA",
                    width,
                    height
                );

                Ok(Self {
                    dll,
                    api,
                    profile,
                    session,
                    bitstream_bufs,
                    mapped_in_flight: vec![std::ptr::null_mut(); NVENC_SLOT_COUNT],
                    to_send: 0,
                    got_output: 0,
                    ts_queue: BFrameTimestampQueue::new(fps, b_frames),
                    pending_bitrate_kbps: None,
                    registered: Vec::with_capacity(NVENC_SLOT_COUNT + 2),
                    init_params,
                    encode_config,
                    overload_guard: EncoderOverloadGuard::new(fps),
                    width,
                    height,
                    frame_duration_ms: (1000 / fps) as u64,
                    friendly_name: if b_frames > 0 {
                        format!("NVIDIA NVENC D3D11 (P5 HQ + {b_frames}B + Spatial AQ + 2-Pass)")
                    } else {
                        "NVIDIA NVENC D3D11 (P5 HQ + Spatial AQ + 2-Pass)".to_string()
                    },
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
        // Defer reconfigure if B-frames are currently buffered so we never reconfigure mid-mini-GOP
        if self.got_output < self.to_send {
            self.pending_bitrate_kbps = Some(new_bitrate_kbps);
            return Ok(());
        }
        self.apply_bitrate_reconfigure(new_bitrate_kbps)
    }

    fn apply_bitrate_reconfigure(&mut self, new_bitrate_kbps: u32) -> Result<()> {
        let reconf = self
            .api
            .nvEncReconfigureEncoder
            .ok_or_else(|| anyhow!("nvEncReconfigureEncoder is null"))?;

        let new_bps = new_bitrate_kbps.max(300) * 1000;
        self.encode_config.rcParams.averageBitRate = new_bps;
        self.encode_config.rcParams.maxBitRate = new_bps;
        self.encode_config.rcParams.vbvBufferSize = (new_bps / 4) * 3;
        self.encode_config.rcParams.vbvInitialDelay = (new_bps / 4) * 3;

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
                "NVIDIA NVENC D3D11 (P4 Auto-Balanced + 2B + Spatial AQ + 2-Pass)".to_string();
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

    /// Encode a D3D11 NV12 texture directly into FLV AVC NALU tag(s) (`Bytes`),
    /// supporting NVENC B-frame reordering (`NV_ENC_ERR_NEED_MORE_INPUT`) with
    /// strictly monotonic DTS and non-negative FLV CTS.
    /// Returns `(discovered_inband_seq_hdr, friendly_name_changed)`.
    pub fn encode_into_flv(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        timestamp_ms: u64,
        force_idr: bool,
        need_seq_hdr: bool,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
    ) -> Result<(Option<Bytes>, bool)> {
        if self.got_output == self.to_send {
            if let Some(pending_kbps) = self.pending_bitrate_kbps.take() {
                if let Err(e) = self.apply_bitrate_reconfigure(pending_kbps) {
                    tracing::warn!("Deferred NVENC bitrate reconfigure ({pending_kbps}kbps) failed: {e:#}");
                }
            }
        }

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

        let slot = self.to_send % self.bitstream_bufs.len();
        // Safety guard: never overwrite a still-mapped slot
        if !self.mapped_in_flight[slot].is_null() {
            bail!(
                "NVENC in-flight ring exhausted (to_send={}, got_output={})",
                self.to_send,
                self.got_output
            );
        }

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
        let input_pts = self.ts_queue.prepare_input_pts(timestamp_ms);
        let mut pic_params: NV_ENC_PIC_PARAMS =
            unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        pic_params.version = self.profile.pic_params_ver;
        pic_params.inputWidth = self.width;
        pic_params.inputHeight = self.height;
        pic_params.inputPitch = 0;
        pic_params.inputBuffer = mapped;
        pic_params.outputBitstream = self.bitstream_bufs[slot];
        pic_params.bufferFmt = _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
        pic_params.pictureStruct = _NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
        pic_params.inputTimeStamp = input_pts;
        pic_params.inputDuration = self.frame_duration_ms;
        if force_idr {
            pic_params.encodePicFlags = (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32)
                | (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32);
        }

        let st = unsafe { encode_fn(self.session, &mut pic_params) };
        if st != NVENC_OK && st != NVENC_NEED_MORE_INPUT {
            unsafe {
                let _ = unmap_fn(self.session, mapped);
            }
            bail!("nvEncEncodePicture failed: {st:?}");
        }

        self.mapped_in_flight[slot] = mapped;
        self.ts_queue.on_submitted(timestamp_ms);
        self.to_send += 1;

        if st == NVENC_NEED_MORE_INPUT {
            // Frame buffered in NVENC's B-frame reorder queue; keep input mapped until drained.
            return Ok((None, false));
        }

        // Drain all completed bitstream slots in FIFO decode order (`got_output .. to_send`).
        let mut discovered_hdr: Option<Bytes> = None;
        let mut drained: u32 = 0;
        let mut drain_err: Option<anyhow::Error> = None;

        while self.got_output < self.to_send {
            let out_slot = self.got_output % self.bitstream_bufs.len();
            let bs_buf = self.bitstream_bufs[out_slot];
            self.got_output += 1;

            if drain_err.is_none() {
                let mut lock_params: NV_ENC_LOCK_BITSTREAM =
                    unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
                lock_params.version = self.profile.lock_bs_ver;
                lock_params.outputBitstream = bs_buf;
                let lst = unsafe { lock_fn(self.session, &mut lock_params) };
                if lst != NVENC_OK {
                    drain_err = Some(anyhow!("nvEncLockBitstream failed: {lst:?}"));
                } else {
                    let out_pts = lock_params.outputTimeStamp;
                    let (dts_ms, cts_ms) = self.ts_queue.on_output(out_pts);
                    let avg_qp = lock_params.frameAvgQP;
                    if !lock_params.bitstreamBufferPtr.is_null()
                        && lock_params.bitstreamSizeInBytes > 0
                    {
                        let slice = unsafe {
                            std::slice::from_raw_parts(
                                lock_params.bitstreamBufferPtr as *const u8,
                                lock_params.bitstreamSizeInBytes as usize,
                            )
                        };
                        if need_seq_hdr && discovered_hdr.is_none() {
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
                        if let Some((tag, is_keyframe)) = flv::build_avc_nalu_tag(slice, cts_ms) {
                            out_tags.push((Bytes::from(tag), dts_ms, is_keyframe, avg_qp));
                        }
                    }
                    let _ = unsafe { unlock_fn(self.session, bs_buf) };
                    drained += 1;
                }
            }

            // Always unmap the input resource for this slot once drained (even on lock error)
            let in_mapped = self.mapped_in_flight[out_slot];
            if !in_mapped.is_null() {
                self.mapped_in_flight[out_slot] = std::ptr::null_mut();
                unsafe {
                    let _ = unmap_fn(self.session, in_mapped);
                }
            }
        }

        if let Some(err) = drain_err {
            return Err(err);
        }

        let mut name_changed = false;
        if drained > 0 {
            let per_frame_ms = (hw_t0.elapsed().as_secs_f64() * 1000.0) / (drained as f64);
            for _ in 0..drained {
                if let Some(avg_ms) = self.overload_guard.record_ms(per_frame_ms) {
                    name_changed = self.step_down_to_p4(avg_ms);
                }
            }
        }
        Ok((discovered_hdr, name_changed))
    }
}

impl Drop for NvencD3d11Encoder {
    fn drop(&mut self) {
        if let Some(unmap_fn) = self.api.nvEncUnmapInputResource {
            for ptr in self.mapped_in_flight.iter_mut() {
                if !ptr.is_null() {
                    let p = *ptr;
                    *ptr = std::ptr::null_mut();
                    unsafe {
                        let _ = unmap_fn(self.session, p);
                    }
                }
            }
        }
        if let Some(unreg) = self.api.nvEncUnregisterResource {
            for (_, reg) in self.registered.drain(..) {
                unsafe {
                    let _ = unreg(self.session, reg);
                }
            }
        }
        if let Some(destroy_bs) = self.api.nvEncDestroyBitstreamBuffer {
            for bs in self.bitstream_bufs.drain(..) {
                if !bs.is_null() {
                    unsafe {
                        let _ = destroy_bs(self.session, bs);
                    }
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
