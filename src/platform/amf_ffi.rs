//! Minimal zero-dependency MIT C-ABI bindings for AMD Advanced Media Framework (`amfrt64.dll`),
//! verified against official GPUOpen AMF headers (`Factory.h`, `Context.h`, `Component.h`,
//! `Data.h`, `Buffer.h`, `Surface.h`, `Variant.h`, `VideoEncoderVCE.h`).
//!
//! Includes `AmfEncoderCore` (pure D3D11 zero-copy H.264 encoder for Radeon RX 6000/7000/9000)
//! and an in-process C-ABI vtable Mock AMD AMF Driver Emulator in `#[cfg(test)]`.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use crate::protocol::flv;
use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use std::ffi::c_void;
use std::time::Duration;

pub type amf_long = i32;
pub type amf_int32 = i32;
pub type amf_uint32 = u32;
pub type amf_int64 = i64;
pub type amf_uint64 = u64;
pub type amf_size = usize;
pub type amf_pts = i64;
pub type amf_bool = u8;
pub type AMF_RESULT = i32;

pub const AMF_OK: AMF_RESULT = 0;
pub const AMF_EOF: AMF_RESULT = 23;
pub const AMF_REPEAT: AMF_RESULT = 24;
pub const AMF_INPUT_FULL: AMF_RESULT = 25;

pub const AMF_DX11_0: i32 = 110;
pub const AMF_SURFACE_NV12: i32 = 1;

pub const AMF_VARIANT_EMPTY: i32 = 0;
pub const AMF_VARIANT_BOOL: i32 = 1;
pub const AMF_VARIANT_INT64: i32 = 2;
pub const AMF_VARIANT_SIZE: i32 = 5;
pub const AMF_VARIANT_RATE: i32 = 7;
pub const AMF_VARIANT_INTERFACE: i32 = 12;

// VideoEncoderVCE.h enum constants
pub const AMF_USAGE_TRANSCODING: i64 = 0;
pub const AMF_USAGE_LOW_LATENCY_HIGH_QUALITY: i64 = 5;
pub const AMF_PROFILE_HIGH: i64 = 100;
pub const AMF_H264_LEVEL_4_2: i64 = 42;
pub const AMF_SCANTYPE_PROGRESSIVE: i64 = 0;
pub const AMF_RC_CBR: i64 = 1;
pub const AMF_QUALITY_BALANCED: i64 = 0;
pub const AMF_QUALITY_QUALITY: i64 = 2;
pub const AMF_CODING_CABAC: i64 = 1;
/// Official `AMF_VIDEO_ENCODER_PICTURE_TYPE_ENUM` from GPUOpen `VideoEncoderVCE.h`:
/// NONE = 0, SKIP = 1, IDR = 2, I = 3, P = 4, B = 5.
pub const AMF_PICTURE_TYPE_IDR: i64 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AMFGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// Official `IID_AMFBuffer` from `AMF/core/Buffer.h`.
pub const IID_AMF_BUFFER: AMFGuid = AMFGuid {
    data1: 0xb04b_7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AMFSize {
    pub width: amf_int32,
    pub height: amf_int32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AMFRate {
    pub num: amf_uint32,
    pub den: amf_uint32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AMFVariantData {
    pub bool_value: amf_bool,
    pub int64_value: amf_int64,
    pub double_value: f64,
    pub p_interface: *mut AMFInterface,
    pub size_value: AMFSize,
    pub rate_value: AMFRate,
    pub _rect_pad: [i32; 4], // ensures 16-byte union size matching AMFRect / AMFFloatVector4D
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AMFVariantStruct {
    pub variant_type: i32,
    pub data: AMFVariantData,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<AMFVariantStruct>() == 24);

impl AMFVariantStruct {
    pub fn empty() -> Self {
        Self {
            variant_type: AMF_VARIANT_EMPTY,
            data: AMFVariantData { _rect_pad: [0; 4] },
        }
    }

    pub fn from_bool(v: bool) -> Self {
        Self {
            variant_type: AMF_VARIANT_BOOL,
            data: AMFVariantData {
                bool_value: if v { 1 } else { 0 },
            },
        }
    }

    pub fn from_i64(v: i64) -> Self {
        Self {
            variant_type: AMF_VARIANT_INT64,
            data: AMFVariantData { int64_value: v },
        }
    }

    pub fn from_size(width: i32, height: i32) -> Self {
        Self {
            variant_type: AMF_VARIANT_SIZE,
            data: AMFVariantData {
                size_value: AMFSize { width, height },
            },
        }
    }

    pub fn from_rate(num: u32, den: u32) -> Self {
        Self {
            variant_type: AMF_VARIANT_RATE,
            data: AMFVariantData {
                rate_value: AMFRate { num, den },
            },
        }
    }
}

pub type FnAmfQueryVersion = unsafe extern "C" fn(*mut amf_uint64) -> AMF_RESULT;
pub type FnAmfInit = unsafe extern "C" fn(amf_uint64, *mut *mut AMFFactory) -> AMF_RESULT;

// === Opaque COM-style AMF Objects ===

#[repr(C)]
pub struct AMFInterface {
    pub pVtbl: *const AMFInterfaceVtbl,
}

#[repr(C)]
pub struct AMFInterfaceVtbl {
    pub Acquire: unsafe extern "system" fn(*mut AMFInterface) -> amf_long,
    pub Release: unsafe extern "system" fn(*mut AMFInterface) -> amf_long,
    pub QueryInterface:
        unsafe extern "system" fn(*mut AMFInterface, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
}

#[repr(C)]
pub struct AMFFactory {
    pub pVtbl: *const AMFFactoryVtbl,
}

#[repr(C)]
pub struct AMFFactoryVtbl {
    pub CreateContext: unsafe extern "system" fn(*mut AMFFactory, *mut *mut AMFContext) -> AMF_RESULT,
    pub CreateComponent: unsafe extern "system" fn(
        *mut AMFFactory,
        *mut AMFContext,
        *const u16,
        *mut *mut AMFComponent,
    ) -> AMF_RESULT,
    pub SetCacheFolder: *const c_void,
    pub GetCacheFolder: *const c_void,
    pub GetDebug: *const c_void,
    pub GetTrace: *const c_void,
    pub GetPrograms: *const c_void,
}

#[repr(C)]
pub struct AMFContext {
    pub pVtbl: *const AMFContextVtbl,
}

#[repr(C)]
pub struct AMFContextVtbl {
    // AMFInterface (3)
    pub Acquire: unsafe extern "system" fn(*mut AMFContext) -> amf_long,
    pub Release: unsafe extern "system" fn(*mut AMFContext) -> amf_long,
    pub QueryInterface: *const c_void,
    // AMFPropertyStorage (10)
    pub _prop_storage: [*const c_void; 10],
    // AMFContext
    pub Terminate: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // DX9 (4)
    pub _dx9: [*const c_void; 4],
    // DX11 (4)
    pub InitDX11: unsafe extern "system" fn(*mut AMFContext, *mut c_void, i32) -> AMF_RESULT,
    pub _dx11_rest: [*const c_void; 3],
    // OpenCL (8), OpenGL (5), XV (4), Gralloc (4), Alloc (3)
    pub _other_apis: [*const c_void; 24],
    // Wrap existing objects: HostBuf, HostSurf, DX9Surf, DX11Surf
    pub _wrap_host_buf: *const c_void,
    pub _wrap_host_surf: *const c_void,
    pub _wrap_dx9_surf: *const c_void,
    pub CreateSurfaceFromDX11Native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> AMF_RESULT,
}

#[repr(C)]
pub struct AMFComponent {
    pub pVtbl: *const AMFComponentVtbl,
}

#[repr(C)]
pub struct AMFComponentVtbl {
    // AMFInterface (3)
    pub Acquire: unsafe extern "system" fn(*mut AMFComponent) -> amf_long,
    pub Release: unsafe extern "system" fn(*mut AMFComponent) -> amf_long,
    pub QueryInterface: *const c_void,
    // AMFPropertyStorage (10)
    pub SetProperty:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, AMFVariantStruct) -> AMF_RESULT,
    pub GetProperty: unsafe extern "system" fn(
        *mut AMFComponent,
        *const u16,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    pub _prop_rest: [*const c_void; 8],
    // AMFPropertyStorageEx (4)
    pub _prop_ex: [*const c_void; 4],
    // AMFComponent
    pub Init: unsafe extern "system" fn(*mut AMFComponent, i32, amf_int32, amf_int32) -> AMF_RESULT,
    pub ReInit: *const c_void,
    pub Terminate: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub Drain: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub Flush: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub SubmitInput: unsafe extern "system" fn(*mut AMFComponent, *mut AMFData) -> AMF_RESULT,
    pub QueryOutput: unsafe extern "system" fn(*mut AMFComponent, *mut *mut AMFData) -> AMF_RESULT,
}

#[repr(C)]
pub struct AMFData {
    pub pVtbl: *const AMFDataVtbl,
}

#[repr(C)]
pub struct AMFDataVtbl {
    // AMFInterface (3)
    pub Acquire: unsafe extern "system" fn(*mut AMFData) -> amf_long,
    pub Release: unsafe extern "system" fn(*mut AMFData) -> amf_long,
    pub QueryInterface:
        unsafe extern "system" fn(*mut AMFData, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    // AMFPropertyStorage (10)
    pub SetProperty:
        unsafe extern "system" fn(*mut AMFData, *const u16, AMFVariantStruct) -> AMF_RESULT,
    pub GetProperty:
        unsafe extern "system" fn(*mut AMFData, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    pub _prop_rest: [*const c_void; 8],
    // AMFData (10)
    pub _data_misc: [*const c_void; 6],
    pub SetPts: unsafe extern "system" fn(*mut AMFData, amf_pts),
    pub GetPts: unsafe extern "system" fn(*mut AMFData) -> amf_pts,
    pub SetDuration: unsafe extern "system" fn(*mut AMFData, amf_pts),
    pub GetDuration: unsafe extern "system" fn(*mut AMFData) -> amf_pts,
}

#[repr(C)]
pub struct AMFSurface {
    pub pVtbl: *const AMFDataVtbl, // prefix layout identical to AMFDataVtbl for Release/SetPts/SetDuration
}

#[repr(C)]
pub struct AMFBuffer {
    pub pVtbl: *const AMFBufferVtbl,
}

#[repr(C)]
pub struct AMFBufferVtbl {
    // AMFInterface (3)
    pub Acquire: unsafe extern "system" fn(*mut AMFBuffer) -> amf_long,
    pub Release: unsafe extern "system" fn(*mut AMFBuffer) -> amf_long,
    pub QueryInterface: *const c_void,
    // AMFPropertyStorage (10)
    pub SetProperty: *const c_void,
    pub GetProperty:
        unsafe extern "system" fn(*mut AMFBuffer, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    pub _prop_rest: [*const c_void; 8],
    // AMFData (10)
    pub _data_misc: [*const c_void; 6],
    pub SetPts: *const c_void,
    pub GetPts: unsafe extern "system" fn(*mut AMFBuffer) -> amf_pts,
    pub SetDuration: *const c_void,
    pub GetDuration: *const c_void,
    // AMFBuffer
    pub SetSize: *const c_void,
    pub GetSize: unsafe extern "system" fn(*mut AMFBuffer) -> amf_size,
    pub GetNative: unsafe extern "system" fn(*mut AMFBuffer) -> *mut c_void,
}

unsafe impl Sync for AMFFactoryVtbl {}
unsafe impl Sync for AMFContextVtbl {}
unsafe impl Sync for AMFComponentVtbl {}
unsafe impl Sync for AMFDataVtbl {}
unsafe impl Sync for AMFBufferVtbl {}

const fn utf16_lit<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    assert!(bytes.len() + 1 == N);
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

const W_AVG_QP: [u16; 24] = utf16_lit("StatisticsFeedbackAvgQP");
const W_FORCE_PIC: [u16; 17] = utf16_lit("ForcePictureType");
const W_INSERT_SPS: [u16; 10] = utf16_lit("InsertSPS");
const W_INSERT_PPS: [u16; 10] = utf16_lit("InsertPPS");
const W_TARGET_BPS: [u16; 14] = utf16_lit("TargetBitrate");
const W_PEAK_BPS: [u16; 12] = utf16_lit("PeakBitrate");
const W_VBV_SIZE: [u16; 14] = utf16_lit("VBVBufferSize");
const W_EXTRA_DATA: [u16; 10] = utf16_lit("ExtraData");

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RAII release guard so wrapped D3D11 `AMFSurface` pointers never leak on early error returns.
struct AmfDataGuard(*mut AMFData);

impl Drop for AmfDataGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ((*(*self.0).pVtbl).Release)(self.0);
            }
        }
    }
}

/// Pure-Rust zero-copy AMD AMF D3D11 H.264 encoder core.
/// Works identically against the real Windows `amfrt64.dll` runtime and our C-ABI test emulator.
pub struct AmfEncoderCore {
    context: *mut AMFContext,
    encoder: *mut AMFComponent,
    frame_duration_100ns: i64,
    query_timeout_supported: bool,
    pub friendly_name: String,
}

unsafe impl Send for AmfEncoderCore {}

impl AmfEncoderCore {
    pub unsafe fn from_factory(
        factory: *mut AMFFactory,
        d3d11_device_raw: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        amf_version: u64,
    ) -> Result<Self> {
        if factory.is_null() {
            bail!("AMFFactory pointer is null");
        }
        let mut context: *mut AMFContext = std::ptr::null_mut();
        let res = ((*(*factory).pVtbl).CreateContext)(factory, &mut context);
        if res != AMF_OK || context.is_null() {
            bail!("AMFFactory::CreateContext failed (AMF_RESULT={res})");
        }

        let init_res = (|| -> Result<Self> {
            let res = ((*(*context).pVtbl).InitDX11)(context, d3d11_device_raw, AMF_DX11_0);
            if res != AMF_OK {
                bail!("AMFContext::InitDX11 failed (AMF_RESULT={res})");
            }

            let comp_id = to_wide_z("AMFVideoEncoderVCE_AVC");
            let mut encoder: *mut AMFComponent = std::ptr::null_mut();
            let res = ((*(*factory).pVtbl).CreateComponent)(
                factory,
                context,
                comp_id.as_ptr(),
                &mut encoder,
            );
            if res != AMF_OK || encoder.is_null() {
                bail!("AMFFactory::CreateComponent(AMFVideoEncoderVCE_AVC) failed (AMF_RESULT={res})");
            }

            let configure_res = (|| -> Result<bool> {
                let set_prop = |name: &str, val: AMFVariantStruct| -> AMF_RESULT {
                    let w = to_wide_z(name);
                    ((*(*encoder).pVtbl).SetProperty)(encoder, w.as_ptr(), val)
                };

                // Prefer Low-Latency High-Quality usage (RDNA2/3/4), falling back to Transcoding
                let usage_res = set_prop(
                    "Usage",
                    AMFVariantStruct::from_i64(AMF_USAGE_LOW_LATENCY_HIGH_QUALITY),
                );
                if usage_res != AMF_OK {
                    let _ = set_prop("Usage", AMFVariantStruct::from_i64(AMF_USAGE_TRANSCODING));
                }

                let fps = fps.max(1);
                let bps = (bitrate_kbps.max(300) as i64) * 1000;
                let _ = set_prop("Profile", AMFVariantStruct::from_i64(AMF_PROFILE_HIGH));
                let _ = set_prop("ProfileLevel", AMFVariantStruct::from_i64(AMF_H264_LEVEL_4_2));
                let _ = set_prop("ScanType", AMFVariantStruct::from_i64(AMF_SCANTYPE_PROGRESSIVE));
                let _ = set_prop(
                    "FrameSize",
                    AMFVariantStruct::from_size(width as i32, height as i32),
                );
                let _ = set_prop("FrameRate", AMFVariantStruct::from_rate(fps, 1));

                let q_res = set_prop(
                    "QualityPreset",
                    AMFVariantStruct::from_i64(AMF_QUALITY_QUALITY),
                );
                if q_res != AMF_OK {
                    let _ = set_prop(
                        "QualityPreset",
                        AMFVariantStruct::from_i64(AMF_QUALITY_BALANCED),
                    );
                }

                let _ = set_prop("RateControlMethod", AMFVariantStruct::from_i64(AMF_RC_CBR));
                let _ = set_prop("TargetBitrate", AMFVariantStruct::from_i64(bps));
                let _ = set_prop("PeakBitrate", AMFVariantStruct::from_i64(bps));
                let _ = set_prop("VBVBufferSize", AMFVariantStruct::from_i64(bps));
                let _ = set_prop("EnforceHRD", AMFVariantStruct::from_bool(true));
                let _ = set_prop("FillerDataEnable", AMFVariantStruct::from_bool(false));
                let _ = set_prop("MaxConsecutiveBPictures", AMFVariantStruct::from_i64(0));
                let _ = set_prop("BPicturesPattern", AMFVariantStruct::from_i64(0));
                let _ = set_prop("IDRPeriod", AMFVariantStruct::from_i64((fps * 2) as i64));
                let _ = set_prop(
                    "HeaderInsertionSpacing",
                    AMFVariantStruct::from_i64((fps * 2) as i64),
                );
                let _ = set_prop("CABACEnable", AMFVariantStruct::from_i64(AMF_CODING_CABAC));

                let vbaq_ok = set_prop("EnableVBAQ", AMFVariantStruct::from_bool(true)) == AMF_OK;
                let hmqb_ok =
                    set_prop("HighMotionQualityBoostEnable", AMFVariantStruct::from_bool(true))
                        == AMF_OK;
                let _ = set_prop("StatisticsFeedback", AMFVariantStruct::from_bool(true));
                let query_timeout_supported =
                    set_prop("QueryTimeout", AMFVariantStruct::from_i64(16)) == AMF_OK;

                let res = ((*(*encoder).pVtbl).Init)(
                    encoder,
                    AMF_SURFACE_NV12,
                    width as i32,
                    height as i32,
                );
                if res != AMF_OK {
                    bail!("AMFComponent::Init(NV12 {width}x{height}) failed (AMF_RESULT={res})");
                }

                let amf_maj = (amf_version >> 48) & 0xFFFF;
                let amf_min = (amf_version >> 32) & 0xFFFF;
                let amf_rel = (amf_version >> 16) & 0xFFFF;
                tracing::info!(
                    "AMD AMF D3D11 initialized (AMF {amf_maj}.{amf_min}.{amf_rel}): {width}x{height} @ {fps}fps, CBR={bitrate_kbps}kbps, Quality, VBAQ={vbaq_ok}, HighMotionBoost={hmqb_ok}, QueryTimeout={query_timeout_supported}, 0 B-frames, 0 OpenCL"
                );
                Ok(query_timeout_supported)
            })();

            let query_timeout_supported = match configure_res {
                Ok(qt) => qt,
                Err(e) => {
                    let _ = ((*(*encoder).pVtbl).Terminate)(encoder);
                    let _ = ((*(*encoder).pVtbl).Release)(encoder);
                    return Err(e);
                }
            };

            Ok(Self {
                context,
                encoder,
                frame_duration_100ns: 10_000_000 / (fps.max(1) as i64),
                query_timeout_supported,
                friendly_name: "AMD AMF D3D11 (Quality + VBAQ + High-Motion Boost)".to_string(),
            })
        })();

        if init_res.is_err() {
            let _ = ((*(*context).pVtbl).Terminate)(context);
            let _ = ((*(*context).pVtbl).Release)(context);
        }
        init_res
    }

    pub fn set_bitrate_kbps(&mut self, new_bitrate_kbps: u32) -> Result<()> {
        let bps = (new_bitrate_kbps.max(300) as i64) * 1000;
        unsafe {
            let r1 = ((*(*self.encoder).pVtbl).SetProperty)(
                self.encoder,
                W_TARGET_BPS.as_ptr(),
                AMFVariantStruct::from_i64(bps),
            );
            let _ = ((*(*self.encoder).pVtbl).SetProperty)(
                self.encoder,
                W_PEAK_BPS.as_ptr(),
                AMFVariantStruct::from_i64(bps),
            );
            let _ = ((*(*self.encoder).pVtbl).SetProperty)(
                self.encoder,
                W_VBV_SIZE.as_ptr(),
                AMFVariantStruct::from_i64(bps),
            );
            if r1 != AMF_OK {
                bail!("AMF SetProperty(TargetBitrate={new_bitrate_kbps}kbps) failed ({r1})");
            }
        }
        Ok(())
    }

    pub fn sequence_header_annex_b(&self) -> Option<Vec<u8>> {
        let mut var = AMFVariantStruct::empty();
        let res = unsafe {
            ((*(*self.encoder).pVtbl).GetProperty)(self.encoder, W_EXTRA_DATA.as_ptr(), &mut var)
        };
        if res != AMF_OK || var.variant_type != AMF_VARIANT_INTERFACE {
            return None;
        }
        let iface = unsafe { var.data.p_interface };
        if iface.is_null() {
            return None;
        }
        let mut buf_ptr: *mut c_void = std::ptr::null_mut();
        let qi = unsafe {
            ((*(*iface).pVtbl).QueryInterface)(iface, &IID_AMF_BUFFER, &mut buf_ptr)
        };
        let out = if qi == AMF_OK && !buf_ptr.is_null() {
            let buf = buf_ptr as *mut AMFBuffer;
            let size = unsafe { ((*(*buf).pVtbl).GetSize)(buf) };
            let ptr = unsafe { ((*(*buf).pVtbl).GetNative)(buf) } as *const u8;
            let bytes = if !ptr.is_null() && size > 0 {
                Some(unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec())
            } else {
                None
            };
            unsafe {
                ((*(*buf).pVtbl).Release)(buf);
            }
            bytes
        } else {
            None
        };
        unsafe {
            ((*(*iface).pVtbl).Release)(iface);
        }
        out
    }

    /// Submit one D3D11 NV12 texture pointer zero-copy and drain ready FLV AVC tags + hardware QP.
    /// Returns an in-band FLV AVC sequence header if `need_seq_hdr` is true and SPS/PPS are found.
    pub unsafe fn encode_dx11_raw_into_flv(
        &mut self,
        dx11_tex_raw: *mut c_void,
        timestamp_ms: u64,
        force_idr: bool,
        need_seq_hdr: bool,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
    ) -> Result<Option<Bytes>> {
        let mut surface: *mut AMFSurface = std::ptr::null_mut();
        let res = ((*(*self.context).pVtbl).CreateSurfaceFromDX11Native)(
            self.context,
            dx11_tex_raw,
            &mut surface,
            std::ptr::null_mut(),
        );
        if res != AMF_OK || surface.is_null() {
            bail!("AMFContext::CreateSurfaceFromDX11Native failed (AMF_RESULT={res})");
        }

        let data_guard = AmfDataGuard(surface as *mut AMFData);
        let data = data_guard.0;
        ((*(*data).pVtbl).SetPts)(data, (timestamp_ms as i64) * 10_000);
        ((*(*data).pVtbl).SetDuration)(data, self.frame_duration_100ns);
        if force_idr {
            let _ = ((*(*data).pVtbl).SetProperty)(
                data,
                W_FORCE_PIC.as_ptr(),
                AMFVariantStruct::from_i64(AMF_PICTURE_TYPE_IDR),
            );
            let _ = ((*(*data).pVtbl).SetProperty)(
                data,
                W_INSERT_SPS.as_ptr(),
                AMFVariantStruct::from_bool(true),
            );
            let _ = ((*(*data).pVtbl).SetProperty)(
                data,
                W_INSERT_PPS.as_ptr(),
                AMFVariantStruct::from_bool(true),
            );
        }

        let mut discovered_hdr: Option<Bytes> = None;
        let mut submit_res = ((*(*self.encoder).pVtbl).SubmitInput)(self.encoder, data);
        if submit_res == AMF_INPUT_FULL {
            if let Some(h) = self.drain_outputs(out_tags, need_seq_hdr)? {
                discovered_hdr = Some(h);
            }
            submit_res = ((*(*self.encoder).pVtbl).SubmitInput)(self.encoder, data);
        }
        drop(data_guard);

        if submit_res != AMF_OK && submit_res != AMF_INPUT_FULL {
            return Err(anyhow!(
                "AMFComponent::SubmitInput failed (AMF_RESULT={submit_res})"
            ));
        }

        if let Some(h) = self.drain_outputs(out_tags, need_seq_hdr && discovered_hdr.is_none())? {
            discovered_hdr = Some(h);
        }
        Ok(discovered_hdr)
    }

    unsafe fn drain_outputs(
        &mut self,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
        need_seq_hdr: bool,
    ) -> Result<Option<Bytes>> {
        let mut discovered_hdr: Option<Bytes> = None;
        let mut repeat_polls = 0u32;
        let mut drained = 0u32;

        while drained < 4 {
            let mut out_data: *mut AMFData = std::ptr::null_mut();
            let res = ((*(*self.encoder).pVtbl).QueryOutput)(self.encoder, &mut out_data);
            if res == AMF_REPEAT || out_data.is_null() {
                if !self.query_timeout_supported && out_tags.is_empty() && repeat_polls < 32 {
                    repeat_polls += 1;
                    std::thread::sleep(Duration::from_micros(250));
                    continue;
                }
                break;
            }
            if res != AMF_OK {
                bail!("AMFComponent::QueryOutput failed (AMF_RESULT={res})");
            }
            drained += 1;

            let mut buf_ptr: *mut c_void = std::ptr::null_mut();
            let qi = ((*(*out_data).pVtbl).QueryInterface)(
                out_data,
                &IID_AMF_BUFFER,
                &mut buf_ptr,
            );
            if qi == AMF_OK && !buf_ptr.is_null() {
                let buf = buf_ptr as *mut AMFBuffer;
                let pts_100ns = ((*(*buf).pVtbl).GetPts)(buf);
                let ts_ms = (pts_100ns / 10_000).max(0) as u32;
                let size = ((*(*buf).pVtbl).GetSize)(buf);
                let ptr = ((*(*buf).pVtbl).GetNative)(buf) as *const u8;

                let mut qp_var = AMFVariantStruct::empty();
                let avg_qp = if ((*(*buf).pVtbl).GetProperty)(buf, W_AVG_QP.as_ptr(), &mut qp_var)
                    == AMF_OK
                    && qp_var.variant_type == AMF_VARIANT_INT64
                {
                    qp_var.data.int64_value.clamp(0, 51) as u32
                } else {
                    0
                };

                if !ptr.is_null() && size > 0 {
                    let slice = std::slice::from_raw_parts(ptr, size);
                    if need_seq_hdr && discovered_hdr.is_none() {
                        if let Some((sps, pps)) = flv::extract_sps_pps(slice) {
                            if let Some(hdr) = flv::build_avc_sequence_header(&sps, &pps) {
                                tracing::info!(
                                    "Extracted in-band SPS/PPS from AMD AMF frame (sps={}B, pps={}B)",
                                    sps.len(),
                                    pps.len()
                                );
                                discovered_hdr = Some(Bytes::from(hdr));
                            }
                        }
                    }
                    if let Some((tag, is_kf)) = flv::build_avc_nalu_tag(slice, 0) {
                        out_tags.push((Bytes::from(tag), ts_ms, is_kf, avg_qp));
                    }
                }
                ((*(*buf).pVtbl).Release)(buf);
            }
            ((*(*out_data).pVtbl).Release)(out_data);
        }
        Ok(discovered_hdr)
    }
}

impl Drop for AmfEncoderCore {
    fn drop(&mut self) {
        unsafe {
            if !self.encoder.is_null() {
                let _ = ((*(*self.encoder).pVtbl).Drain)(self.encoder);
                let _ = ((*(*self.encoder).pVtbl).Terminate)(self.encoder);
                let _ = ((*(*self.encoder).pVtbl).Release)(self.encoder);
            }
            if !self.context.is_null() {
                let _ = ((*(*self.context).pVtbl).Terminate)(self.context);
                let _ = ((*(*self.context).pVtbl).Release)(self.context);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI32, Ordering};

    unsafe fn wstr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    // === In-Process C-ABI Mock AMD Radeon RX 6000/7000 `amfrt64.dll` Driver Emulator ===

    #[repr(C)]
    struct MockBuffer {
        vtbl: *const AMFBufferVtbl,
        refcount: AtomicI32,
        pts: i64,
        avg_qp: i64,
        bytes: Vec<u8>,
    }

    unsafe extern "system" fn mock_buf_acquire(p: *mut AMFBuffer) -> amf_long {
        let b = &*(p as *mut MockBuffer);
        b.refcount.fetch_add(1, Ordering::Relaxed) + 1
    }
    unsafe extern "system" fn mock_buf_release(p: *mut AMFBuffer) -> amf_long {
        let b = p as *mut MockBuffer;
        let prev = (*b).refcount.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            drop(Box::from_raw(b));
            0
        } else {
            prev - 1
        }
    }
    unsafe extern "system" fn mock_buf_qi(
        p: *mut AMFInterface,
        guid: *const AMFGuid,
        out: *mut *mut c_void,
    ) -> AMF_RESULT {
        if *guid == IID_AMF_BUFFER {
            mock_buf_acquire(p as *mut AMFBuffer);
            *out = p as *mut c_void;
            AMF_OK
        } else {
            8 // AMF_NO_INTERFACE
        }
    }
    unsafe extern "system" fn mock_buf_get_prop(
        p: *mut AMFBuffer,
        name: *const u16,
        val: *mut AMFVariantStruct,
    ) -> AMF_RESULT {
        let b = &*(p as *mut MockBuffer);
        if wstr_to_string(name) == "StatisticsFeedbackAvgQP" {
            *val = AMFVariantStruct::from_i64(b.avg_qp);
            AMF_OK
        } else {
            11 // AMF_NOT_FOUND
        }
    }
    unsafe extern "system" fn mock_buf_get_pts(p: *mut AMFBuffer) -> amf_pts {
        (*(p as *mut MockBuffer)).pts
    }
    unsafe extern "system" fn mock_buf_get_size(p: *mut AMFBuffer) -> amf_size {
        (*(p as *mut MockBuffer)).bytes.len()
    }
    unsafe extern "system" fn mock_buf_get_native(p: *mut AMFBuffer) -> *mut c_void {
        (*(p as *mut MockBuffer)).bytes.as_mut_ptr() as *mut c_void
    }

    static MOCK_BUF_VTBL: AMFBufferVtbl = AMFBufferVtbl {
        Acquire: mock_buf_acquire,
        Release: mock_buf_release,
        QueryInterface: mock_buf_qi as *const c_void,
        SetProperty: std::ptr::null(),
        GetProperty: mock_buf_get_prop,
        _prop_rest: [std::ptr::null(); 8],
        _data_misc: [std::ptr::null(); 6],
        SetPts: std::ptr::null(),
        GetPts: mock_buf_get_pts,
        SetDuration: std::ptr::null(),
        GetDuration: std::ptr::null(),
        SetSize: std::ptr::null(),
        GetSize: mock_buf_get_size,
        GetNative: mock_buf_get_native,
    };

    #[repr(C)]
    struct MockSurface {
        vtbl: *const AMFDataVtbl,
        pts: i64,
        duration: i64,
        force_pic_type: i64,
        insert_sps: bool,
        insert_pps: bool,
    }

    unsafe extern "system" fn mock_surf_acquire(_: *mut AMFData) -> amf_long {
        1
    }
    unsafe extern "system" fn mock_surf_release(p: *mut AMFData) -> amf_long {
        drop(Box::from_raw(p as *mut MockSurface));
        0
    }
    unsafe extern "system" fn mock_surf_qi(
        _: *mut AMFData,
        _: *const AMFGuid,
        _: *mut *mut c_void,
    ) -> AMF_RESULT {
        8
    }
    unsafe extern "system" fn mock_surf_set_prop(
        p: *mut AMFData,
        name: *const u16,
        val: AMFVariantStruct,
    ) -> AMF_RESULT {
        let s = &mut *(p as *mut MockSurface);
        match wstr_to_string(name).as_str() {
            "ForcePictureType" => s.force_pic_type = val.data.int64_value,
            "InsertSPS" => s.insert_sps = val.data.bool_value != 0,
            "InsertPPS" => s.insert_pps = val.data.bool_value != 0,
            _ => {}
        }
        AMF_OK
    }
    unsafe extern "system" fn mock_surf_get_prop(
        _: *mut AMFData,
        _: *const u16,
        _: *mut AMFVariantStruct,
    ) -> AMF_RESULT {
        11
    }
    unsafe extern "system" fn mock_surf_set_pts(p: *mut AMFData, pts: amf_pts) {
        (*(p as *mut MockSurface)).pts = pts;
    }
    unsafe extern "system" fn mock_surf_get_pts(p: *mut AMFData) -> amf_pts {
        (*(p as *mut MockSurface)).pts
    }
    unsafe extern "system" fn mock_surf_set_dur(p: *mut AMFData, d: amf_pts) {
        (*(p as *mut MockSurface)).duration = d;
    }
    unsafe extern "system" fn mock_surf_get_dur(p: *mut AMFData) -> amf_pts {
        (*(p as *mut MockSurface)).duration
    }

    static MOCK_SURF_VTBL: AMFDataVtbl = AMFDataVtbl {
        Acquire: mock_surf_acquire,
        Release: mock_surf_release,
        QueryInterface: mock_surf_qi,
        SetProperty: mock_surf_set_prop,
        GetProperty: mock_surf_get_prop,
        _prop_rest: [std::ptr::null(); 8],
        _data_misc: [std::ptr::null(); 6],
        SetPts: mock_surf_set_pts,
        GetPts: mock_surf_get_pts,
        SetDuration: mock_surf_set_dur,
        GetDuration: mock_surf_get_dur,
    };

    #[repr(C)]
    struct MockComponent {
        vtbl: *const AMFComponentVtbl,
        props: HashMap<String, i64>,
        inited: bool,
        frame_idx: u32,
        pending: Vec<*mut MockBuffer>,
    }

    unsafe extern "system" fn mock_comp_acquire(_: *mut AMFComponent) -> amf_long {
        1
    }
    unsafe extern "system" fn mock_comp_release(p: *mut AMFComponent) -> amf_long {
        drop(Box::from_raw(p as *mut MockComponent));
        0
    }
    unsafe extern "system" fn mock_comp_set_prop(
        p: *mut AMFComponent,
        name: *const u16,
        val: AMFVariantStruct,
    ) -> AMF_RESULT {
        let c = &mut *(p as *mut MockComponent);
        let key = wstr_to_string(name);
        let stored = match val.variant_type {
            AMF_VARIANT_BOOL => val.data.bool_value as i64,
            AMF_VARIANT_INT64 => val.data.int64_value,
            AMF_VARIANT_SIZE => ((val.data.size_value.width as i64) << 32)
                | (val.data.size_value.height as i64 & 0xFFFF_FFFF),
            AMF_VARIANT_RATE => val.data.rate_value.num as i64,
            _ => 0,
        };
        c.props.insert(key, stored);
        AMF_OK
    }
    unsafe extern "system" fn mock_comp_get_prop(
        _p: *mut AMFComponent,
        name: *const u16,
        out: *mut AMFVariantStruct,
    ) -> AMF_RESULT {
        if wstr_to_string(name) == "ExtraData" {
            let sps_pps = vec![
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
            ];
            let buf = Box::into_raw(Box::new(MockBuffer {
                vtbl: &MOCK_BUF_VTBL,
                refcount: AtomicI32::new(1),
                pts: 0,
                avg_qp: 0,
                bytes: sps_pps,
            }));
            *out = AMFVariantStruct {
                variant_type: AMF_VARIANT_INTERFACE,
                data: AMFVariantData {
                    p_interface: buf as *mut AMFInterface,
                },
            };
            AMF_OK
        } else {
            11
        }
    }
    unsafe extern "system" fn mock_comp_init(
        p: *mut AMFComponent,
        fmt: i32,
        w: amf_int32,
        h: amf_int32,
    ) -> AMF_RESULT {
        assert_eq!(fmt, AMF_SURFACE_NV12);
        assert_eq!((w, h), (1920, 1080));
        (*(p as *mut MockComponent)).inited = true;
        AMF_OK
    }
    unsafe extern "system" fn mock_comp_ok(_: *mut AMFComponent) -> AMF_RESULT {
        AMF_OK
    }
    unsafe extern "system" fn mock_comp_submit(
        p: *mut AMFComponent,
        data: *mut AMFData,
    ) -> AMF_RESULT {
        let c = &mut *(p as *mut MockComponent);
        let surf = &*(data as *mut MockSurface);
        let pts = surf.pts;
        c.frame_idx += 1;
        let forced_idr = surf.force_pic_type == AMF_PICTURE_TYPE_IDR;
        let mut bytes = Vec::new();
        if c.frame_idx == 1 || forced_idr {
            if surf.insert_sps && surf.insert_pps {
                bytes.extend_from_slice(&[
                    0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
                ]);
            }
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        } else {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x11, 0x22]);
        }
        let buf = Box::into_raw(Box::new(MockBuffer {
            vtbl: &MOCK_BUF_VTBL,
            refcount: AtomicI32::new(1),
            pts,
            avg_qp: 21,
            bytes,
        }));
        c.pending.push(buf);
        AMF_OK
    }
    unsafe extern "system" fn mock_comp_query(
        p: *mut AMFComponent,
        out: *mut *mut AMFData,
    ) -> AMF_RESULT {
        let c = &mut *(p as *mut MockComponent);
        if c.pending.is_empty() {
            *out = std::ptr::null_mut();
            AMF_REPEAT
        } else {
            *out = c.pending.remove(0) as *mut AMFData;
            AMF_OK
        }
    }

    static MOCK_COMP_VTBL: AMFComponentVtbl = AMFComponentVtbl {
        Acquire: mock_comp_acquire,
        Release: mock_comp_release,
        QueryInterface: std::ptr::null(),
        SetProperty: mock_comp_set_prop,
        GetProperty: mock_comp_get_prop,
        _prop_rest: [std::ptr::null(); 8],
        _prop_ex: [std::ptr::null(); 4],
        Init: mock_comp_init,
        ReInit: std::ptr::null(),
        Terminate: mock_comp_ok,
        Drain: mock_comp_ok,
        Flush: mock_comp_ok,
        SubmitInput: mock_comp_submit,
        QueryOutput: mock_comp_query,
    };

    #[repr(C)]
    struct MockContext {
        vtbl: *const AMFContextVtbl,
        dx11_inited: bool,
    }

    unsafe extern "system" fn mock_ctx_acquire(_: *mut AMFContext) -> amf_long {
        1
    }
    unsafe extern "system" fn mock_ctx_release(p: *mut AMFContext) -> amf_long {
        drop(Box::from_raw(p as *mut MockContext));
        0
    }
    unsafe extern "system" fn mock_ctx_terminate(_: *mut AMFContext) -> AMF_RESULT {
        AMF_OK
    }
    unsafe extern "system" fn mock_ctx_init_dx11(
        p: *mut AMFContext,
        dev: *mut c_void,
        ver: i32,
    ) -> AMF_RESULT {
        assert!(!dev.is_null());
        assert_eq!(ver, AMF_DX11_0);
        (*(p as *mut MockContext)).dx11_inited = true;
        AMF_OK
    }
    unsafe extern "system" fn mock_ctx_wrap_dx11(
        _p: *mut AMFContext,
        tex: *mut c_void,
        out: *mut *mut AMFSurface,
        _obs: *mut c_void,
    ) -> AMF_RESULT {
        assert!(!tex.is_null());
        *out = Box::into_raw(Box::new(MockSurface {
            vtbl: &MOCK_SURF_VTBL,
            pts: 0,
            duration: 0,
            force_pic_type: 0,
            insert_sps: false,
            insert_pps: false,
        })) as *mut AMFSurface;
        AMF_OK
    }

    static MOCK_CTX_VTBL: AMFContextVtbl = AMFContextVtbl {
        Acquire: mock_ctx_acquire,
        Release: mock_ctx_release,
        QueryInterface: std::ptr::null(),
        _prop_storage: [std::ptr::null(); 10],
        Terminate: mock_ctx_terminate,
        _dx9: [std::ptr::null(); 4],
        InitDX11: mock_ctx_init_dx11,
        _dx11_rest: [std::ptr::null(); 3],
        _other_apis: [std::ptr::null(); 24],
        _wrap_host_buf: std::ptr::null(),
        _wrap_host_surf: std::ptr::null(),
        _wrap_dx9_surf: std::ptr::null(),
        CreateSurfaceFromDX11Native: mock_ctx_wrap_dx11,
    };

    #[repr(C)]
    struct MockFactory {
        vtbl: *const AMFFactoryVtbl,
        last_comp: *mut MockComponent,
    }

    unsafe extern "system" fn mock_fac_create_ctx(
        _p: *mut AMFFactory,
        out: *mut *mut AMFContext,
    ) -> AMF_RESULT {
        *out = Box::into_raw(Box::new(MockContext {
            vtbl: &MOCK_CTX_VTBL,
            dx11_inited: false,
        })) as *mut AMFContext;
        AMF_OK
    }
    unsafe extern "system" fn mock_fac_create_comp(
        p: *mut AMFFactory,
        _ctx: *mut AMFContext,
        id: *const u16,
        out: *mut *mut AMFComponent,
    ) -> AMF_RESULT {
        assert_eq!(wstr_to_string(id), "AMFVideoEncoderVCE_AVC");
        let comp = Box::into_raw(Box::new(MockComponent {
            vtbl: &MOCK_COMP_VTBL,
            props: HashMap::new(),
            inited: false,
            frame_idx: 0,
            pending: Vec::new(),
        }));
        (*(p as *mut MockFactory)).last_comp = comp;
        *out = comp as *mut AMFComponent;
        AMF_OK
    }

    static MOCK_FAC_VTBL: AMFFactoryVtbl = AMFFactoryVtbl {
        CreateContext: mock_fac_create_ctx,
        CreateComponent: mock_fac_create_comp,
        SetCacheFolder: std::ptr::null(),
        GetCacheFolder: std::ptr::null(),
        GetDebug: std::ptr::null(),
        GetTrace: std::ptr::null(),
        GetPrograms: std::ptr::null(),
    };

    #[test]
    fn mock_amd_rx6000_amf_driver_emulates_zero_copy_vbaq_cbr_abr_and_qp() {
        let mut factory = MockFactory {
            vtbl: &MOCK_FAC_VTBL,
            last_comp: std::ptr::null_mut(),
        };
        let amf_ver = (1u64 << 48) | (4u64 << 32) | (35u64 << 16);
        let mut core = unsafe {
            AmfEncoderCore::from_factory(
                &mut factory as *mut MockFactory as *mut AMFFactory,
                0xDEAD_BEEF as *mut c_void,
                1920,
                1080,
                60,
                6000,
                amf_ver,
            )
            .expect("AMF mock init")
        };

        // Verify all RX 6000/7000 quality properties were configured via C-ABI vtables
        unsafe {
            let comp = &*factory.last_comp;
            assert!(comp.inited);
            assert_eq!(comp.props.get("EnableVBAQ"), Some(&1));
            assert_eq!(comp.props.get("HighMotionQualityBoostEnable"), Some(&1));
            assert_eq!(comp.props.get("QualityPreset"), Some(&AMF_QUALITY_QUALITY));
            assert_eq!(comp.props.get("RateControlMethod"), Some(&AMF_RC_CBR));
            assert_eq!(comp.props.get("TargetBitrate"), Some(&6_000_000));
            assert_eq!(comp.props.get("MaxConsecutiveBPictures"), Some(&0));
            assert_eq!(comp.props.get("BPicturesPattern"), Some(&0));
            assert_eq!(comp.props.get("IDRPeriod"), Some(&120));
            assert_eq!(comp.props.get("HeaderInsertionSpacing"), Some(&120));
            assert_eq!(comp.props.get("CABACEnable"), Some(&AMF_CODING_CABAC));
        }

        // Verify SPS/PPS ExtraData extraction
        let extra = core.sequence_header_annex_b().expect("AMF ExtraData SPS/PPS");
        let (sps, pps) = flv::extract_sps_pps(&extra).expect("valid SPS/PPS");
        assert!(flv::build_avc_sequence_header(&sps, &pps).is_some());

        // Encode 3 frames: initial IDR, P-frame, then mid-GOP forced IDR with in-band SPS/PPS discovery
        let mut tags = Vec::new();
        let hdr_inband = unsafe {
            core.encode_dx11_raw_into_flv(0xCAFE as *mut c_void, 16, false, false, &mut tags)
                .unwrap();
            core.encode_dx11_raw_into_flv(0xCAFE as *mut c_void, 33, false, false, &mut tags)
                .unwrap();
            core.encode_dx11_raw_into_flv(0xCAFE as *mut c_void, 50, true, true, &mut tags)
                .unwrap()
        };
        assert_eq!(tags.len(), 3);
        assert!(tags[0].2, "first frame must be IDR keyframe");
        assert_eq!(tags[0].1, 16);
        assert_eq!(tags[0].3, 21, "hardware StatisticsFeedbackAvgQP");
        assert!(!tags[1].2, "second frame must be P-frame");
        assert!(tags[2].2, "third frame with force_idr=true must be IDR keyframe");
        assert!(hdr_inband.is_some(), "in-band SPS/PPS sequence header must be extracted");

        // Dynamic ABR bitrate update
        core.set_bitrate_kbps(4200).unwrap();
        unsafe {
            let comp = &*factory.last_comp;
            assert_eq!(comp.props.get("TargetBitrate"), Some(&4_200_000));
            assert_eq!(comp.props.get("PeakBitrate"), Some(&4_200_000));
            assert_eq!(comp.props.get("VBVBufferSize"), Some(&4_200_000));
        }
    }
}
