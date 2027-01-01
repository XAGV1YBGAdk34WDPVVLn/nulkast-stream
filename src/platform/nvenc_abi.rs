//! Cross-platform NVENC SDK 11.0–12.1 ABI version negotiation, overload step-down policy,
//! and an in-process C-ABI Mock RTX 3000 NVENC driver emulator for deterministic testing.

use anyhow::{bail, Result};
use std::collections::VecDeque;

const BIT31: u32 = 1u32 << 31;

#[inline]
const fn struct_ver(api_ver: u32, ver: u32) -> u32 {
    api_ver | (ver << 16) | (0x7 << 28)
}

/// Exact NVENC C-ABI struct version words for SDK 11.0, 11.1, 12.0, and 12.1.
/// Every struct in `nvEncodeAPI.h` preserves fixed byte size via `reserved[]` arrays
/// across SDK 11.0–12.1, so negotiating `.version` headers lets older RTX 2000/3000
/// OEM drivers stay on native zero-CUDA D3D11 NVENC instead of falling back to MFT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvencVersionProfile {
    pub major: u32,
    pub minor: u32,
    pub api_version: u32,
    pub fn_list_ver: u32,
    pub open_session_ver: u32,
    pub caps_param_ver: u32,
    pub preset_config_ver: u32,
    pub config_ver: u32,
    pub init_params_ver: u32,
    pub reconf_params_ver: u32,
    pub create_bs_ver: u32,
    pub seq_param_ver: u32,
    pub reg_resource_ver: u32,
    pub map_resource_ver: u32,
    pub pic_params_ver: u32,
    pub lock_bs_ver: u32,
}

impl NvencVersionProfile {
    pub const fn for_sdk(major: u32, minor: u32) -> Option<Self> {
        let api_version = major | (minor << 24);
        match (major, minor) {
            (12, 1) => Some(Self {
                major,
                minor,
                api_version,
                fn_list_ver: struct_ver(api_version, 2),
                open_session_ver: struct_ver(api_version, 1),
                caps_param_ver: struct_ver(api_version, 1),
                preset_config_ver: struct_ver(api_version, 4) | BIT31,
                config_ver: struct_ver(api_version, 8) | BIT31,
                init_params_ver: struct_ver(api_version, 6) | BIT31,
                reconf_params_ver: struct_ver(api_version, 1) | BIT31,
                create_bs_ver: struct_ver(api_version, 1),
                seq_param_ver: struct_ver(api_version, 1),
                reg_resource_ver: struct_ver(api_version, 4),
                map_resource_ver: struct_ver(api_version, 4),
                pic_params_ver: struct_ver(api_version, 6) | BIT31,
                lock_bs_ver: struct_ver(api_version, 1) | BIT31,
            }),
            (12, 0) => Some(Self {
                major,
                minor,
                api_version,
                fn_list_ver: struct_ver(api_version, 2),
                open_session_ver: struct_ver(api_version, 1),
                caps_param_ver: struct_ver(api_version, 1),
                preset_config_ver: struct_ver(api_version, 4) | BIT31,
                config_ver: struct_ver(api_version, 8) | BIT31,
                init_params_ver: struct_ver(api_version, 5) | BIT31,
                reconf_params_ver: struct_ver(api_version, 1) | BIT31,
                create_bs_ver: struct_ver(api_version, 1),
                seq_param_ver: struct_ver(api_version, 1),
                reg_resource_ver: struct_ver(api_version, 4),
                map_resource_ver: struct_ver(api_version, 4),
                pic_params_ver: struct_ver(api_version, 6) | BIT31,
                lock_bs_ver: struct_ver(api_version, 2),
            }),
            (11, 1) | (11, 0) => Some(Self {
                major,
                minor,
                api_version,
                fn_list_ver: struct_ver(api_version, 2),
                open_session_ver: struct_ver(api_version, 1),
                caps_param_ver: struct_ver(api_version, 1),
                preset_config_ver: struct_ver(api_version, 4) | BIT31,
                config_ver: struct_ver(api_version, 7) | BIT31,
                init_params_ver: struct_ver(api_version, 5) | BIT31,
                reconf_params_ver: struct_ver(api_version, 1) | BIT31,
                create_bs_ver: struct_ver(api_version, 1),
                seq_param_ver: struct_ver(api_version, 1),
                reg_resource_ver: struct_ver(api_version, 3),
                map_resource_ver: struct_ver(api_version, 4),
                pic_params_ver: struct_ver(api_version, 4) | BIT31,
                lock_bs_ver: struct_ver(api_version, 1),
            }),
            _ => None,
        }
    }

    /// Negotiate the highest supported NVENC SDK profile `<= driver_max_ver`
    /// (encoded by `NvEncodeAPIGetMaxSupportedVersion` as `(major << 4) | minor`),
    /// optionally capped by `max_override` (e.g. `NULKAST_MAX_NVENC_API=11.0`).
    pub fn negotiate(driver_max_ver: u32, max_override: Option<(u32, u32)>) -> Result<Self> {
        let driver_pair = (driver_max_ver >> 4, driver_max_ver & 0xF);
        let cap = match max_override {
            Some(ov) => driver_pair.min(ov),
            None => driver_pair,
        };
        for &(maj, min) in &[(12u32, 1u32), (12, 0), (11, 1), (11, 0)] {
            if (maj, min) <= cap {
                if let Some(p) = Self::for_sdk(maj, min) {
                    return Ok(p);
                }
            }
        }
        bail!(
            "NVIDIA driver NVENC max version {}.{} is below minimum supported 11.0 (update driver)",
            driver_pair.0,
            driver_pair.1
        );
    }
}

/// Parse an override string like `"11.0"`, `"11.1"`, `"12.0"`, or `"12.1"`.
pub fn parse_api_override(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.trim().split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Protects older single-engine GPUs (e.g., RTX 3050 Laptop at 99% GPU load) by
/// stepping down NVENC Preset `P5 -> P4` once if rolling 300-frame average hardware
/// encode time exceeds `14.5 ms` (>87% of a 60 FPS frame budget). Never triggers on
/// faster GPUs like RTX 5080 (~4.6 ms).
#[derive(Debug, Clone)]
pub struct EncoderOverloadGuard {
    window_frames: u32,
    threshold_ms: f64,
    sum_ms: f64,
    count: u32,
    stepped_down: bool,
}

impl EncoderOverloadGuard {
    pub fn new(fps: u32) -> Self {
        let budget_ms = 1000.0 / (fps.max(1) as f64);
        Self {
            window_frames: (fps.max(1) * 5).max(150),
            threshold_ms: (budget_ms * 0.87).max(14.5),
            sum_ms: 0.0,
            count: 0,
            stepped_down: false,
        }
    }

    /// Record one frame's hardware encode time in milliseconds.
    /// Returns `Some(avg_ms)` the single time overload step-down should trigger.
    pub fn record_ms(&mut self, ms: f64) -> Option<f64> {
        if self.stepped_down {
            return None;
        }
        self.sum_ms += ms;
        self.count += 1;
        if self.count >= self.window_frames {
            let avg = self.sum_ms / (self.count as f64);
            self.sum_ms = 0.0;
            self.count = 0;
            if avg > self.threshold_ms {
                self.stepped_down = true;
                return Some(avg);
            }
        }
        None
    }

    #[allow(dead_code)]
    pub fn is_stepped_down(&self) -> bool {
        self.stepped_down
    }
}

/// Computes strictly monotonic FLV DTS and non-negative Composition Time (`CTS = PTS - DTS`)
/// for H.264 streams with B-frame reordering (`b_frames >= 0`).
///
/// Shifting submitted PTS forward by `ceil(b_frames * 1000 / fps)` guarantees `CTS >= 0`
/// across normal `I B B P` mini-GOPs, forced mid-GOP IDRs, and transient OS/GPU stalls.
#[derive(Debug, Clone)]
pub struct BFrameTimestampQueue {
    reorder_delay_ms: u64,
    dts_fifo: VecDeque<u64>,
    last_dts_ms: Option<u64>,
}

impl BFrameTimestampQueue {
    pub fn new(fps: u32, b_frames: u32) -> Self {
        let reorder_delay_ms = if b_frames == 0 {
            0
        } else {
            ((b_frames as u64) * 1000).div_ceil(fps.max(1) as u64)
        };
        Self {
            reorder_delay_ms,
            dts_fifo: VecDeque::with_capacity(8),
            last_dts_ms: None,
        }
    }

    #[inline]
    pub fn prepare_input_pts(&self, raw_ts_ms: u64) -> u64 {
        raw_ts_ms.saturating_add(self.reorder_delay_ms)
    }

    #[inline]
    pub fn on_submitted(&mut self, raw_ts_ms: u64) {
        self.dts_fifo.push_back(raw_ts_ms);
    }

    /// Map a decoded-order encoder output `output_pts_ms` to `(flv_dts_ms, flv_cts_ms)`.
    /// Guarantees `flv_dts_ms` is monotonically non-decreasing and `flv_cts_ms >= 0`.
    pub fn on_output(&mut self, output_pts_ms: u64) -> (u32, i32) {
        let queued_dts = self
            .dts_fifo
            .pop_front()
            .unwrap_or_else(|| output_pts_ms.saturating_sub(self.reorder_delay_ms));
        // Never allow DTS > PTS (e.g. if a large stall occurred mid-mini-GOP),
        // while still guaranteeing monotonic non-decreasing DTS.
        let mut dts = queued_dts.min(output_pts_ms);
        if let Some(prev) = self.last_dts_ms {
            if dts < prev {
                dts = prev;
            }
        }
        self.last_dts_ms = Some(dts);
        let cts = (output_pts_ms as i64 - dts as i64).clamp(0, 8_388_607) as i32;
        (dts as u32, cts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::nvenc_ffi::*;
    use crate::protocol::flv;
    use std::cell::RefCell;
    use std::ffi::c_void;

    #[test]
    fn negotiates_sdk_versions_across_rtx3000_to_rtx5080() {
        // Modern RTX 5080 driver (13.1) -> uses 12.1
        let p = NvencVersionProfile::negotiate((13 << 4) | 1, None).unwrap();
        assert_eq!((p.major, p.minor), (12, 1));
        assert_eq!(p.config_ver, NV_ENC_CONFIG_VER);
        assert_eq!(p.init_params_ver, NV_ENC_INITIALIZE_PARAMS_VER);
        assert_eq!(p.pic_params_ver, NV_ENC_PIC_PARAMS_VER);
        assert_eq!(p.lock_bs_ver, NV_ENC_LOCK_BITSTREAM_VER);
        assert_eq!(p.reg_resource_ver, NV_ENC_REGISTER_RESOURCE_VER);

        // Older RTX 3000 OEM driver at 12.0
        let p120 = NvencVersionProfile::negotiate((12 << 4) | 0, None).unwrap();
        assert_eq!((p120.major, p120.minor), (12, 0));
        assert_eq!((p120.init_params_ver >> 16) & 0xFF, 5);
        assert_eq!((p120.lock_bs_ver >> 16) & 0xFF, 2);
        assert_eq!(p120.lock_bs_ver & BIT31, 0);

        // Day-1 RTX 3000 Ampere driver at 11.0 & 11.1
        let p110 = NvencVersionProfile::negotiate((11 << 4) | 0, None).unwrap();
        assert_eq!((p110.major, p110.minor), (11, 0));
        assert_eq!((p110.config_ver >> 16) & 0xFF, 7);
        assert_eq!((p110.pic_params_ver >> 16) & 0xFF, 4);
        assert_eq!((p110.reg_resource_ver >> 16) & 0xFF, 3);

        // Forced override (used for real-driver emulation on RTX 5080)
        let pov = NvencVersionProfile::negotiate((13 << 4) | 1, parse_api_override("11.0")).unwrap();
        assert_eq!((pov.major, pov.minor), (11, 0));

        // Too old (10.0) fails cleanly
        assert!(NvencVersionProfile::negotiate((10 << 4) | 0, None).is_err());
    }

    #[test]
    fn overload_guard_ignores_fast_gpu_and_steps_down_overloaded_gpu() {
        // Fast GPU (RTX 5080 @ 4.6ms): never triggers across 1000 frames
        let mut fast = EncoderOverloadGuard::new(60);
        for _ in 0..1000 {
            assert!(fast.record_ms(4.6).is_none());
        }
        assert!(!fast.is_stepped_down());

        // Overloaded RTX 3050 Laptop @ 15.8ms: triggers once after 300 frames
        let mut slow = EncoderOverloadGuard::new(60);
        let mut triggered = None;
        for _ in 0..300 {
            if let Some(avg) = slow.record_ms(15.8) {
                triggered = Some(avg);
            }
        }
        assert!(triggered.unwrap() > 15.0);
        assert!(slow.is_stepped_down());
        // Never triggers a second time
        for _ in 0..600 {
            assert!(slow.record_ms(18.0).is_none());
        }
    }

    // === In-Process C-ABI Mock RTX 3000 NVENC Driver Emulator ===
    struct MockNvencDriver {
        profile: NvencVersionProfile,
        opened: bool,
        initialized: bool,
        last_bitrate_bps: u32,
        last_preset_guid: GUID,
        reconfigure_calls: u32,
        frame_counter: u32,
        bitstream_storage: Vec<u8>,
        sps_pps: Vec<u8>,
    }

    thread_local! {
        static MOCK_DRV: RefCell<Option<MockNvencDriver>> = const { RefCell::new(None) };
    }

    unsafe extern "C" fn mock_open_session_ex(
        params: *mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS,
        encoder: *mut *mut c_void,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let mut opt = cell.borrow_mut();
            let drv = opt.as_mut().unwrap();
            let p = &*params;
            if p.version != drv.profile.open_session_ver || p.apiVersion != drv.profile.api_version {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            if p.deviceType != _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_PARAM;
            }
            drv.opened = true;
            *encoder = 0x1000 as *mut c_void;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_get_preset_ex(
        _enc: *mut c_void,
        _encode_guid: GUID,
        _preset_guid: GUID,
        _tuning: NV_ENC_TUNING_INFO,
        preset_cfg: *mut NV_ENC_PRESET_CONFIG,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let opt = cell.borrow();
            let drv = opt.as_ref().unwrap();
            let cfg = &mut *preset_cfg;
            if cfg.version != drv.profile.preset_config_ver
                || cfg.presetCfg.version != drv.profile.config_ver
            {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_init_encoder(
        _enc: *mut c_void,
        params: *mut NV_ENC_INITIALIZE_PARAMS,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let mut opt = cell.borrow_mut();
            let drv = opt.as_mut().unwrap();
            let p = &*params;
            if p.version != drv.profile.init_params_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            let ec = &*p.encodeConfig;
            if ec.version != drv.profile.config_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            assert_eq!(ec.rcParams.rateControlMode, _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR);
            assert_eq!(ec.rcParams.lowDelayKeyFrameScale, 2);
            assert_eq!(ec.frameIntervalP, 1);
            drv.initialized = true;
            drv.last_bitrate_bps = ec.rcParams.averageBitRate;
            drv.last_preset_guid = p.presetGUID;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_reconf_encoder(
        _enc: *mut c_void,
        params: *mut NV_ENC_RECONFIGURE_PARAMS,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let mut opt = cell.borrow_mut();
            let drv = opt.as_mut().unwrap();
            let p = &*params;
            if p.version != drv.profile.reconf_params_ver
                || p.reInitEncodeParams.version != drv.profile.init_params_ver
            {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            let ec = &*p.reInitEncodeParams.encodeConfig;
            drv.last_bitrate_bps = ec.rcParams.averageBitRate;
            drv.last_preset_guid = p.reInitEncodeParams.presetGUID;
            drv.reconfigure_calls += 1;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_create_bs(
        _enc: *mut c_void,
        params: *mut NV_ENC_CREATE_BITSTREAM_BUFFER,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let opt = cell.borrow();
            let drv = opt.as_ref().unwrap();
            let p = &mut *params;
            if p.version != drv.profile.create_bs_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            p.bitstreamBuffer = 0x2000 as *mut c_void;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_get_seq_params(
        _enc: *mut c_void,
        payload: *mut NV_ENC_SEQUENCE_PARAM_PAYLOAD,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let opt = cell.borrow();
            let drv = opt.as_ref().unwrap();
            let p = &mut *payload;
            if p.version != drv.profile.seq_param_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            let n = drv.sps_pps.len();
            std::ptr::copy_nonoverlapping(drv.sps_pps.as_ptr(), p.spsppsBuffer as *mut u8, n);
            *p.outSPSPPSPayloadSize = n as u32;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_reg_res(
        _enc: *mut c_void,
        params: *mut NV_ENC_REGISTER_RESOURCE,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let opt = cell.borrow();
            let drv = opt.as_ref().unwrap();
            let p = &mut *params;
            if p.version != drv.profile.reg_resource_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            p.registeredResource = 0x3000 as *mut c_void;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_map_res(
        _enc: *mut c_void,
        params: *mut NV_ENC_MAP_INPUT_RESOURCE,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let opt = cell.borrow();
            let drv = opt.as_ref().unwrap();
            let p = &mut *params;
            if p.version != drv.profile.map_resource_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            p.mappedResource = 0x4000 as *mut c_void;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_encode_pic(
        _enc: *mut c_void,
        params: *mut NV_ENC_PIC_PARAMS,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let mut opt = cell.borrow_mut();
            let drv = opt.as_mut().unwrap();
            let p = &*params;
            if p.version != drv.profile.pic_params_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            drv.frame_counter += 1;
            drv.bitstream_storage.clear();
            let forced_idr =
                (p.encodePicFlags & (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32)) != 0;
            let with_sps_pps =
                (p.encodePicFlags & (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32)) != 0;
            if drv.frame_counter == 1 || forced_idr {
                if with_sps_pps {
                    drv.bitstream_storage.extend_from_slice(&drv.sps_pps);
                }
                drv.bitstream_storage
                    .extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
            } else {
                drv.bitstream_storage
                    .extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11]);
            }
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_lock_bs(
        _enc: *mut c_void,
        params: *mut NV_ENC_LOCK_BITSTREAM,
    ) -> NVENCSTATUS {
        MOCK_DRV.with(|cell| {
            let mut opt = cell.borrow_mut();
            let drv = opt.as_mut().unwrap();
            let p = &mut *params;
            if p.version != drv.profile.lock_bs_ver {
                return _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION;
            }
            p.bitstreamBufferPtr = drv.bitstream_storage.as_mut_ptr() as *mut c_void;
            p.bitstreamSizeInBytes = drv.bitstream_storage.len() as u32;
            p.outputTimeStamp = (drv.frame_counter as u64) * 16;
            p.frameAvgQP = 22;
            _NVENCSTATUS::NV_ENC_SUCCESS
        })
    }

    unsafe extern "C" fn mock_ok_2(_: *mut c_void, _: *mut c_void) -> NVENCSTATUS {
        _NVENCSTATUS::NV_ENC_SUCCESS
    }

    #[test]
    fn mock_rtx3000_driver_emulates_nvenc_11_0_and_12_0_strict_abi() {
        for &(maj, min) in &[(11u32, 0u32), (11, 1), (12, 0), (12, 1)] {
            let max_ver = (maj << 4) | min;
            let profile = NvencVersionProfile::negotiate(max_ver, None).unwrap();
            assert_eq!((profile.major, profile.minor), (maj, min));

            MOCK_DRV.with(|cell| {
                *cell.borrow_mut() = Some(MockNvencDriver {
                    profile,
                    opened: false,
                    initialized: false,
                    last_bitrate_bps: 0,
                    last_preset_guid: NV_ENC_PRESET_P1_GUID,
                    reconfigure_calls: 0,
                    frame_counter: 0,
                    bitstream_storage: Vec::new(),
                    sps_pps: vec![
                        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0, 0, 0, 1, 0x68, 0xEE, 0x3C,
                        0x80,
                    ],
                });
            });

            // Verify mismatched 12.1 struct header is strictly rejected on 11.0 driver
            if maj == 11 {
                let mut bad_open: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = Default::default();
                bad_open.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
                bad_open.apiVersion = NVENCAPI_VERSION;
                bad_open.deviceType = _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
                let mut s = std::ptr::null_mut();
                assert_eq!(
                    unsafe { mock_open_session_ex(&mut bad_open, &mut s) },
                    _NVENCSTATUS::NV_ENC_ERR_INVALID_VERSION
                );
            }

            // Open -> Preset -> Init -> SeqHeader -> Register -> Map -> Encode -> Lock -> Reconfigure
            let mut open_p: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = Default::default();
            open_p.version = profile.open_session_ver;
            open_p.apiVersion = profile.api_version;
            open_p.deviceType = _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
            let mut session = std::ptr::null_mut();
            assert_eq!(
                unsafe { mock_open_session_ex(&mut open_p, &mut session) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut preset_cfg: NV_ENC_PRESET_CONFIG =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            preset_cfg.version = profile.preset_config_ver;
            preset_cfg.presetCfg.version = profile.config_ver;
            assert_eq!(
                unsafe {
                    mock_get_preset_ex(
                        session,
                        NV_ENC_CODEC_H264_GUID,
                        NV_ENC_PRESET_P5_GUID,
                        NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY,
                        &mut preset_cfg,
                    )
                },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut ec = preset_cfg.presetCfg;
            ec.version = profile.config_ver;
            ec.frameIntervalP = 1;
            ec.rcParams.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
            ec.rcParams.averageBitRate = 6_000_000;
            ec.rcParams.lowDelayKeyFrameScale = 2;

            let mut init_p: NV_ENC_INITIALIZE_PARAMS =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            init_p.version = profile.init_params_ver;
            init_p.presetGUID = NV_ENC_PRESET_P5_GUID;
            init_p.encodeConfig = &mut ec;
            assert_eq!(
                unsafe { mock_init_encoder(session, &mut init_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut bs_p: NV_ENC_CREATE_BITSTREAM_BUFFER =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            bs_p.version = profile.create_bs_ver;
            assert_eq!(
                unsafe { mock_create_bs(session, &mut bs_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut seq_buf = vec![0u8; 64];
            let mut out_sz = 0u32;
            let mut seq_p: NV_ENC_SEQUENCE_PARAM_PAYLOAD =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            seq_p.version = profile.seq_param_ver;
            seq_p.inBufferSize = 64;
            seq_p.spsppsBuffer = seq_buf.as_mut_ptr() as *mut c_void;
            seq_p.outSPSPPSPayloadSize = &mut out_sz;
            assert_eq!(
                unsafe { mock_get_seq_params(session, &mut seq_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            let (sps, pps) = flv::extract_sps_pps(&seq_buf[..out_sz as usize]).unwrap();
            assert!(flv::build_avc_sequence_header(&sps, &pps).is_some());

            let mut reg_p: NV_ENC_REGISTER_RESOURCE =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            reg_p.version = profile.reg_resource_ver;
            assert_eq!(
                unsafe { mock_reg_res(session, &mut reg_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut map_p: NV_ENC_MAP_INPUT_RESOURCE =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            map_p.version = profile.map_resource_ver;
            map_p.registeredResource = reg_p.registeredResource;
            assert_eq!(
                unsafe { mock_map_res(session, &mut map_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut pic_p: NV_ENC_PIC_PARAMS =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            pic_p.version = profile.pic_params_ver;
            pic_p.inputBuffer = map_p.mappedResource;
            pic_p.outputBitstream = bs_p.bitstreamBuffer;
            assert_eq!(
                unsafe { mock_encode_pic(session, &mut pic_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            let mut lock_p: NV_ENC_LOCK_BITSTREAM =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            lock_p.version = profile.lock_bs_ver;
            lock_p.outputBitstream = bs_p.bitstreamBuffer;
            assert_eq!(
                unsafe { mock_lock_bs(session, &mut lock_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            let slice = unsafe {
                std::slice::from_raw_parts(
                    lock_p.bitstreamBufferPtr as *const u8,
                    lock_p.bitstreamSizeInBytes as usize,
                )
            };
            let (tag, is_kf) = flv::build_avc_nalu_tag(slice, 0).unwrap();
            assert!(is_kf);
            assert_eq!(tag[0], 0x17);
            assert_eq!(lock_p.frameAvgQP, 22);

            // Frame 2 (P-frame) followed by Frame 3 (forced IDR + SPS/PPS mid-GOP)
            assert_eq!(
                unsafe { mock_encode_pic(session, &mut pic_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            assert_eq!(
                unsafe { mock_lock_bs(session, &mut lock_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            let slice2 = unsafe {
                std::slice::from_raw_parts(
                    lock_p.bitstreamBufferPtr as *const u8,
                    lock_p.bitstreamSizeInBytes as usize,
                )
            };
            let (_, is_kf2) = flv::build_avc_nalu_tag(slice2, 0).unwrap();
            assert!(!is_kf2, "frame 2 without FORCEIDR must be P-frame");

            pic_p.encodePicFlags = (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32)
                | (_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32);
            assert_eq!(
                unsafe { mock_encode_pic(session, &mut pic_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            assert_eq!(
                unsafe { mock_lock_bs(session, &mut lock_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );
            let slice3 = unsafe {
                std::slice::from_raw_parts(
                    lock_p.bitstreamBufferPtr as *const u8,
                    lock_p.bitstreamSizeInBytes as usize,
                )
            };
            assert!(
                flv::extract_sps_pps(slice3).is_some(),
                "forced IDR with OUTPUT_SPSPPS must carry in-band SPS/PPS"
            );
            let (_, is_kf3) = flv::build_avc_nalu_tag(slice3, 0).unwrap();
            assert!(is_kf3, "frame 3 with FORCEIDR must be IDR keyframe");

            assert_eq!(
                unsafe { mock_ok_2(session, map_p.mappedResource) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            // Reconfigure ABR bitrate + P5 -> P4 step-down
            ec.rcParams.averageBitRate = 4_500_000;
            init_p.presetGUID = NV_ENC_PRESET_P4_GUID;
            let mut reconf_p: NV_ENC_RECONFIGURE_PARAMS =
                unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
            reconf_p.version = profile.reconf_params_ver;
            reconf_p.reInitEncodeParams = init_p;
            reconf_p.reInitEncodeParams.encodeConfig = &mut ec;
            assert_eq!(
                unsafe { mock_reconf_encoder(session, &mut reconf_p) },
                _NVENCSTATUS::NV_ENC_SUCCESS
            );

            MOCK_DRV.with(|cell| {
                let drv = cell.borrow();
                let d = drv.as_ref().unwrap();
                assert!(d.opened && d.initialized);
                assert_eq!(d.last_bitrate_bps, 4_500_000);
                assert_eq!(d.last_preset_guid.Data1, NV_ENC_PRESET_P4_GUID.Data1);
                assert_eq!(d.reconfigure_calls, 1);
            });
        }
    }

    #[test]
    fn bframe_timestamp_queue_preserves_monotonic_dts_nonneg_cts_and_pts_order() {
        let mut q = BFrameTimestampQueue::new(60, 2);
        // Simulate 60fps input timestamps (I0, B1, B2, P3, B4, B5, P6)
        let raw_ts = [0u64, 16, 33, 50, 66, 83, 100];
        let in_pts: Vec<u64> = raw_ts.iter().map(|&t| q.prepare_input_pts(t)).collect();
        for &t in &raw_ts {
            q.on_submitted(t);
        }

        // Decode order: I0, P3, B1, B2, P6, B4, B5
        let decode_order = [0usize, 3, 1, 2, 6, 4, 5];
        let mut prev_dts = 0u32;
        let mut recovered_pts = Vec::new();
        for &idx in &decode_order {
            let (dts, cts) = q.on_output(in_pts[idx]);
            assert!(dts >= prev_dts, "DTS went backwards: {dts} < {prev_dts}");
            assert!(cts >= 0, "CTS must be non-negative, got {cts}");
            assert_eq!(dts as i64 + cts as i64, in_pts[idx] as i64);
            prev_dts = dts;
            recovered_pts.push((idx, dts as i64 + cts as i64));
        }
        // Sort by original display index and verify exact original PTS order
        recovered_pts.sort_by_key(|&(idx, _)| idx);
        for w in recovered_pts.windows(2) {
            assert!(w[1].1 > w[0].1, "Recovered PTS not strictly increasing: {recovered_pts:?}");
        }
    }

    #[test]
    fn bframe_timestamp_queue_survives_mid_minigop_stall_and_forced_idr() {
        let mut q = BFrameTimestampQueue::new(60, 2);
        // Frame 0 (IDR) -> immediate
        let p0 = q.prepare_input_pts(0);
        q.on_submitted(0);
        let (d0, c0) = q.on_output(p0);
        assert_eq!((d0, c0), (0, 34));

        // Frame 1 (B1) submitted at 16ms, then 200ms OS stall before Frame 2 (B2) & Frame 3 (P)
        let p1 = q.prepare_input_pts(16);
        let p2 = q.prepare_input_pts(233);
        let p3 = q.prepare_input_pts(250);
        q.on_submitted(16);
        q.on_submitted(233);
        q.on_submitted(250);

        let (d_p3, c_p3) = q.on_output(p3);
        let (d_b1, c_b1) = q.on_output(p1);
        let (d_b2, c_b2) = q.on_output(p2);

        assert!(d_p3 >= d0 && d_b1 >= d_p3 && d_b2 >= d_b1, "DTS must stay monotonic");
        assert!(c_p3 >= 0 && c_b1 >= 0 && c_b2 >= 0, "CTS must stay non-negative");
        assert_eq!(d_p3 as u64 + c_p3 as u64, p3);
        assert_eq!(d_b1 as u64 + c_b1 as u64, p1);
        assert_eq!(d_b2 as u64 + c_b2 as u64, p2);

        // Forced IDR right after a single buffered B-frame (flushes 2 frames)
        let p4 = q.prepare_input_pts(266);
        let p5 = q.prepare_input_pts(283);
        q.on_submitted(266);
        q.on_submitted(283);
        let (d4, c4) = q.on_output(p4);
        let (d5, c5) = q.on_output(p5);
        assert!(d4 >= d_b2 && d5 >= d4);
        assert!(c4 >= 0 && c5 >= 0);
        assert_eq!(d4 as u64 + c4 as u64, p4);
        assert_eq!(d5 as u64 + c5 as u64, p5);
    }
}
