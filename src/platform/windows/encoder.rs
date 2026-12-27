//! Unified Windows H.264 video encoder backend:
//! - NVIDIA RTX 2000/3000/4000/5000: native zero-copy NVENC D3D11 (`nvEncodeAPI64.dll`, 0 CUDA)
//! - AMD Radeon RX 6000/7000/9000: native zero-copy AMD AMF D3D11 (`amfrt64.dll`, 0 OpenCL)
//! - Intel Arc / fallback: zero-churn Windows Media Foundation Hardware H.264 MFT (DXGI -> Staging)

use super::encoder_amf::AmfD3d11Encoder;
use super::encoder_h264::HardwareH264Encoder;
use super::encoder_nvenc::NvencD3d11Encoder;
use crate::platform::{VENDOR_AMD, VENDOR_NVIDIA};
use crate::protocol::flv;
use anyhow::Result;
use bytes::Bytes;
use std::sync::atomic::AtomicBool;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

pub enum VideoEncoder {
    Nvenc(NvencD3d11Encoder),
    Amf(AmfD3d11Encoder),
    Mft {
        enc: HardwareH264Encoder,
        switched_to_staging: bool,
    },
}

fn active_vendor_id(d3d_device: &ID3D11Device) -> u32 {
    d3d_device
        .cast::<IDXGIDevice>()
        .ok()
        .and_then(|d| unsafe { d.GetAdapter().ok() })
        .and_then(|a| unsafe { a.GetDesc().ok() })
        .map(|d| d.VendorId)
        .unwrap_or(0)
}

impl VideoEncoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        let override_enc = std::env::var("NULKAST_ENCODER")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase());
        let vendor = active_vendor_id(d3d_device);

        match override_enc.as_deref() {
            Some("nvenc") => {
                return Ok(VideoEncoder::Nvenc(NvencD3d11Encoder::new(
                    d3d_device,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                )?));
            }
            Some("amf") => {
                return Ok(VideoEncoder::Amf(AmfD3d11Encoder::new(
                    d3d_device,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                )?));
            }
            Some("mft") => {
                let enc = HardwareH264Encoder::new(
                    d3d_device,
                    d3d_context,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    true,
                )?;
                return Ok(VideoEncoder::Mft {
                    enc,
                    switched_to_staging: false,
                });
            }
            _ => {}
        }

        if vendor == VENDOR_AMD {
            match AmfD3d11Encoder::new(d3d_device, width, height, fps, bitrate_kbps) {
                Ok(amf) => return Ok(VideoEncoder::Amf(amf)),
                Err(e) => {
                    tracing::warn!(
                        "Native AMD AMF D3D11 init failed ({e:#}); falling back to Media Foundation MFT"
                    );
                }
            }
        } else if vendor == VENDOR_NVIDIA {
            match NvencD3d11Encoder::new(d3d_device, width, height, fps, bitrate_kbps) {
                Ok(nv) => return Ok(VideoEncoder::Nvenc(nv)),
                Err(e) => {
                    tracing::warn!(
                        "Native NVENC D3D11 init failed ({e:#}); falling back to Media Foundation MFT"
                    );
                }
            }
        } else {
            if let Ok(nv) = NvencD3d11Encoder::new(d3d_device, width, height, fps, bitrate_kbps) {
                return Ok(VideoEncoder::Nvenc(nv));
            }
            if let Ok(amf) = AmfD3d11Encoder::new(d3d_device, width, height, fps, bitrate_kbps) {
                return Ok(VideoEncoder::Amf(amf));
            }
        }

        let enc = HardwareH264Encoder::new(
            d3d_device,
            d3d_context,
            width,
            height,
            fps,
            bitrate_kbps,
            true,
        )?;
        Ok(VideoEncoder::Mft {
            enc,
            switched_to_staging: false,
        })
    }

    pub fn friendly_name(&self) -> &str {
        match self {
            VideoEncoder::Nvenc(e) => &e.friendly_name,
            VideoEncoder::Amf(e) => &e.friendly_name,
            VideoEncoder::Mft { enc, .. } => &enc.friendly_name,
        }
    }

    /// Return the FLV AVC Sequence Header (`AVCDecoderConfigurationRecord`) if exposed by the encoder.
    pub fn avc_sequence_header(&self) -> Option<Bytes> {
        let blob = match self {
            VideoEncoder::Nvenc(e) => e.sequence_header_annex_b(),
            VideoEncoder::Amf(e) => e.sequence_header_annex_b(),
            VideoEncoder::Mft { enc, .. } => enc.sequence_header_annex_b(),
        }?;
        let (sps, pps) = flv::extract_sps_pps(&blob)?;
        tracing::info!(
            "Extracted SPS/PPS from {} (sps={}B, pps={}B)",
            self.friendly_name(),
            sps.len(),
            pps.len()
        );
        flv::build_avc_sequence_header(&sps, &pps).map(Bytes::from)
    }

    pub fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<()> {
        match self {
            VideoEncoder::Nvenc(e) => e.set_bitrate_kbps(kbps),
            VideoEncoder::Amf(e) => e.set_bitrate_kbps(kbps),
            VideoEncoder::Mft { enc, .. } => enc.set_bitrate_kbps(kbps),
        }
    }

    /// Encode one NV12 GPU texture into FLV AVC NALU tags appended to `out_tags`.
    /// Returns `Ok((discovered_seq_hdr, encoder_name_changed))`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_to_flv(
        &mut self,
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        ts_ms: u64,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        force_idr: bool,
        need_seq_hdr: bool,
        stop: &AtomicBool,
        out_tags: &mut Vec<(Bytes, u32, bool, u32)>,
    ) -> Result<(Option<Bytes>, bool)> {
        out_tags.clear();
        match self {
            VideoEncoder::Nvenc(e) => {
                e.encode_into_flv(tex, ts_ms, force_idr, need_seq_hdr, out_tags)
            }
            VideoEncoder::Amf(e) => {
                let hdr = e.encode_into_flv(tex, ts_ms, force_idr, need_seq_hdr, out_tags)?;
                Ok((hdr, false))
            }
            VideoEncoder::Mft {
                enc,
                switched_to_staging,
            } => {
                let packets = enc.encode_texture(tex, ts_ms, force_idr, stop)?;
                if !*switched_to_staging && enc.using_dxgi && enc.had_fatal_output_error() {
                    *switched_to_staging = true;
                    tracing::warn!(
                        "DXGI zero-copy encode failed with 0x8000FFFF; switching to staging NV12 buffer"
                    );
                    *enc = HardwareH264Encoder::new(
                        d3d_device,
                        d3d_context,
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        false,
                    )?;
                    tracing::info!("Fallback encoder initialized: {}", enc.friendly_name);
                    let hdr = enc
                        .sequence_header_annex_b()
                        .and_then(|b| flv::extract_sps_pps(&b))
                        .and_then(|(s, p)| flv::build_avc_sequence_header(&s, &p))
                        .map(Bytes::from);
                    return Ok((hdr, true));
                }

                let mut discovered_hdr = None;
                for (annex_b, pkt_ts_ms) in packets {
                    if need_seq_hdr && discovered_hdr.is_none() {
                        if let Some((sps, pps)) = flv::extract_sps_pps(&annex_b) {
                            if let Some(hdr) = flv::build_avc_sequence_header(&sps, &pps) {
                                tracing::info!(
                                    "Extracted SPS/PPS from Annex-B frame (sps={}B, pps={}B)",
                                    sps.len(),
                                    pps.len()
                                );
                                discovered_hdr = Some(Bytes::from(hdr));
                            }
                        }
                    }
                    if let Some((tag, is_keyframe)) = flv::build_avc_nalu_tag(&annex_b, 0) {
                        out_tags.push((Bytes::from(tag), pkt_ts_ms, is_keyframe, 0));
                    }
                }
                Ok((discovered_hdr, false))
            }
        }
    }
}
