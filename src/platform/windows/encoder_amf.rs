//! Native zero-copy AMD AMF D3D11 hardware H.264 encoder for Radeon RX 6000/7000/9000+.
//!
//! Dynamically loads `amfrt64.dll` (bundled inside every AMD Adrenalin driver on Windows)
//! via Win32 `LoadLibraryW` — zero external DLLs shipped, zero OpenCL context, pure D3D11
//! zero-copy with Quality preset, VBAQ, High-Motion Quality Boost, CABAC, and 0 B-frames.

use crate::platform::amf_ffi::{
    AMFFactory, AmfEncoderCore, FnAmfInit, FnAmfQueryVersion, AMF_OK,
};
use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub struct AmfD3d11Encoder {
    core: Option<AmfEncoderCore>,
    dll: HMODULE,
    pub friendly_name: String,
}

unsafe impl Send for AmfD3d11Encoder {}

impl AmfD3d11Encoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        let dll = unsafe { LoadLibraryW(w!("amfrt64.dll")) }
            .context("Failed to load amfrt64.dll (AMD Adrenalin driver required)")?;

        let init = (|| -> Result<Self> {
            let query_proc = unsafe { GetProcAddress(dll, s!("AMFQueryVersion")) }
                .ok_or_else(|| anyhow!("Missing AMFQueryVersion in amfrt64.dll"))?;
            let init_proc = unsafe { GetProcAddress(dll, s!("AMFInit")) }
                .ok_or_else(|| anyhow!("Missing AMFInit in amfrt64.dll"))?;

            let query_ver: FnAmfQueryVersion = unsafe { std::mem::transmute(query_proc) };
            let amf_init: FnAmfInit = unsafe { std::mem::transmute(init_proc) };

            let mut version: u64 = 0;
            let res = unsafe { query_ver(&mut version) };
            if res != AMF_OK {
                bail!("AMFQueryVersion failed (AMF_RESULT={res})");
            }

            let mut factory: *mut AMFFactory = std::ptr::null_mut();
            let res = unsafe { amf_init(version, &mut factory) };
            if res != AMF_OK || factory.is_null() {
                bail!("AMFInit failed (AMF_RESULT={res})");
            }

            let core = unsafe {
                AmfEncoderCore::from_factory(
                    factory,
                    d3d_device.as_raw(),
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    version,
                )?
            };
            let friendly_name = core.friendly_name.clone();
            Ok(Self {
                core: Some(core),
                dll,
                friendly_name,
            })
        })();

        if init.is_err() {
            unsafe {
                let _ = FreeLibrary(dll);
            }
        }
        init
    }

    pub fn set_bitrate_kbps(&mut self, new_bitrate_kbps: u32) -> Result<()> {
        self.core
            .as_mut()
            .ok_or_else(|| anyhow!("AMF encoder closed"))?
            .set_bitrate_kbps(new_bitrate_kbps)
    }

    pub fn sequence_header_annex_b(&self) -> Option<Vec<u8>> {
        self.core.as_ref()?.sequence_header_annex_b()
    }

    pub fn encode_into_flv(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        timestamp_ms: u64,
        force_idr: bool,
        need_seq_hdr: bool,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
    ) -> Result<Option<Bytes>> {
        let core = self
            .core
            .as_mut()
            .ok_or_else(|| anyhow!("AMF encoder closed"))?;
        unsafe {
            core.encode_dx11_raw_into_flv(
                nv12_texture.as_raw(),
                timestamp_ms,
                force_idr,
                need_seq_hdr,
                out_tags,
            )
        }
    }
}

impl Drop for AmfD3d11Encoder {
    fn drop(&mut self) {
        // Must drop AMF context/component BEFORE unloading amfrt64.dll
        self.core.take();
        unsafe {
            let _ = FreeLibrary(self.dll);
        }
    }
}
