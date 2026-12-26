//! Zero-copy Windows Graphics Capture (WGC) + Direct3D 11 VideoProcessor
//! BGRA8 -> NV12 (BT.709) GPU color conversion & scaling.
//!
//! Video frames never leave GPU VRAM:
//!   Game/Display (BGRA8 ID3D11Texture2D)
//!     -> D3D11 VideoProcessorBlt (GPU scale + BT.709 RGB->NV12)
//!     -> NV12 ID3D11Texture2D -> NVIDIA NVENC Hardware MFT

use crate::platform::CaptureTarget;
use anyhow::{anyhow, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible};

/// Ring buffer size so async NVENC can keep 1-3 frames in flight without
/// `VideoProcessorBlt` overwriting an NV12 texture mid-encode.
const NV12_RING_LEN: usize = 4;

pub struct WgcGpuCapture {
    pub d3d_device: ID3D11Device,
    pub d3d_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    video_enum: ID3D11VideoProcessorEnumerator,
    video_processor: ID3D11VideoProcessor,
    nv12_textures: Vec<ID3D11Texture2D>,
    nv12_output_views: Vec<ID3D11VideoProcessorOutputView>,
    nv12_ring_idx: usize,
    standby_tex: ID3D11Texture2D,

    _item: Option<GraphicsCaptureItem>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    _session: Option<GraphicsCaptureSession>,
    prev_wgc_frame: Option<Direct3D11CaptureFrame>,
    winrt_device: IDirect3DDevice,
    last_src_size: (i32, i32),
    out_width: u32,
    out_height: u32,
    fps: u32,
    closed: Arc<AtomicBool>,
    attached_hwnd: Option<isize>,
    last_frame_at: Instant,
    has_frame: bool,
}

impl WgcGpuCapture {
    pub fn new(target: &CaptureTarget, out_width: u32, out_height: u32, fps: u32) -> Result<Self> {
        let (d3d_device, d3d_context) = create_preferred_d3d11_device()?;

        // Enable multithread protection for Media Foundation DXGI Device Manager sharing
        if let Ok(mt) = d3d_device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        // Elevate GPU thread priority slightly so encoding stays smooth under HAGS + 99% game load
        let dxgi_device: IDXGIDevice = d3d_device.cast()?;
        unsafe {
            let _ = dxgi_device.SetGPUThreadPriority(2);
        }

        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let (item_opt, frame_pool_opt, session_opt, closed, attached_hwnd, src_w, src_h, last_src_size) =
            match target {
                CaptureTarget::WaitForWindow { .. } => {
                    let sw = crate::standby::STANDBY_WIDTH;
                    let sh = crate::standby::STANDBY_HEIGHT;
                    (
                        None,
                        None,
                        None,
                        Arc::new(AtomicBool::new(false)),
                        None,
                        sw,
                        sh,
                        (sw as i32, sh as i32),
                    )
                }
                CaptureTarget::Window { hwnd, .. } => {
                    let interop =
                        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                            .context("Failed to get IGraphicsCaptureItemInterop factory")?;
                    let item: GraphicsCaptureItem = unsafe {
                        interop
                            .CreateForWindow(HWND(*hwnd as *mut _))
                            .context("Failed to create WGC capture item for window (is it minimized or closed? Restore it or click Refresh)")?
                    };
                    let closed = Arc::new(AtomicBool::new(false));
                    let closed_flag = closed.clone();
                    let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
                        closed_flag.store(true, Ordering::Relaxed);
                        Ok(())
                    }));
                    let size = item.Size()?;
                    let sw = size.Width.max(16) as u32;
                    let sh = size.Height.max(16) as u32;
                    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                        &winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        3,
                        size,
                    )
                    .context("Failed to create WGC Direct3D11CaptureFramePool")?;
                    let session = frame_pool.CreateCaptureSession(&item)?;
                    let _ = session.SetIsBorderRequired(false);
                    session.StartCapture()?;
                    (
                        Some(item),
                        Some(frame_pool),
                        Some(session),
                        closed,
                        Some(*hwnd),
                        sw,
                        sh,
                        (size.Width, size.Height),
                    )
                }
                CaptureTarget::Monitor { hmonitor } => {
                    let interop =
                        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                            .context("Failed to get IGraphicsCaptureItemInterop factory")?;
                    let item: GraphicsCaptureItem = unsafe {
                        interop
                            .CreateForMonitor(HMONITOR(*hmonitor as *mut _))
                            .context("Failed to create WGC capture item for monitor")?
                    };
                    let closed = Arc::new(AtomicBool::new(false));
                    let closed_flag = closed.clone();
                    let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
                        closed_flag.store(true, Ordering::Relaxed);
                        Ok(())
                    }));
                    let size = item.Size()?;
                    let sw = size.Width.max(16) as u32;
                    let sh = size.Height.max(16) as u32;
                    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                        &winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        3,
                        size,
                    )
                    .context("Failed to create WGC Direct3D11CaptureFramePool")?;
                    let session = frame_pool.CreateCaptureSession(&item)?;
                    let _ = session.SetIsBorderRequired(false);
                    session.StartCapture()?;
                    (
                        Some(item),
                        Some(frame_pool),
                        Some(session),
                        closed,
                        None,
                        sw,
                        sh,
                        (size.Width, size.Height),
                    )
                }
            };

        let standby_desc = D3D11_TEXTURE2D_DESC {
            Width: crate::standby::STANDBY_WIDTH,
            Height: crate::standby::STANDBY_HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut standby_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d_device
                .CreateTexture2D(&standby_desc, None, Some(&mut standby_tex_opt))
                .context("Failed to create standby BGRA8 GPU texture")?;
        }
        let standby_tex =
            standby_tex_opt.ok_or_else(|| anyhow!("Standby texture was null"))?;

        // D3D11 VideoProcessor for zero-copy GPU BGRA8 -> NV12 (BT.709) conversion & scaling
        let video_device: ID3D11VideoDevice = d3d_device
            .cast()
            .context("GPU does not expose ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = d3d_context
            .cast()
            .context("GPU does not expose ID3D11VideoContext")?;

        let (video_enum, video_processor) = create_video_processor(
            &video_device,
            &video_context,
            src_w,
            src_h,
            out_width,
            out_height,
            fps,
        )?;

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: out_width,
            Height: out_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut nv12_textures = Vec::with_capacity(NV12_RING_LEN);
        let mut nv12_output_views = Vec::with_capacity(NV12_RING_LEN);
        for _ in 0..NV12_RING_LEN {
            let mut nv12_tex_opt: Option<ID3D11Texture2D> = None;
            let create_res =
                unsafe { d3d_device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt)) };
            if create_res.is_err() {
                tracing::warn!("CreateTexture2D with SHARED flag failed; retrying without SHARED");
                let mut fallback_desc = nv12_desc;
                fallback_desc.MiscFlags = 0;
                unsafe {
                    d3d_device
                        .CreateTexture2D(&fallback_desc, None, Some(&mut nv12_tex_opt))
                        .context("Failed to create NV12 output GPU texture")?;
                }
            }
            let tex = nv12_tex_opt.ok_or_else(|| anyhow!("NV12 texture was null"))?;
            let ov = create_output_view(&video_device, &tex, &video_enum)?;
            nv12_textures.push(tex);
            nv12_output_views.push(ov);
        }

        Ok(Self {
            d3d_device,
            d3d_context,
            video_device,
            video_context,
            video_enum,
            video_processor,
            nv12_textures,
            nv12_output_views,
            nv12_ring_idx: 0,
            standby_tex,
            _item: item_opt,
            frame_pool: frame_pool_opt,
            _session: session_opt,
            prev_wgc_frame: None,
            winrt_device,
            last_src_size,
            out_width,
            out_height,
            fps: fps.max(1),
            closed,
            attached_hwnd,
            last_frame_at: Instant::now(),
            has_frame: false,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Check both WGC's Closed event and live Win32 window state so killed/replaced
    /// game processes never leave the stream stuck on a dead HWND's frozen frame.
    pub fn is_target_alive(&self) -> bool {
        if self.is_closed() {
            return false;
        }
        if let Some(hwnd) = self.attached_hwnd {
            let h = HWND(hwnd as *mut _);
            unsafe {
                return IsWindow(h).as_bool()
                    && IsWindowVisible(h).as_bool()
                    && !IsIconic(h).as_bool();
            }
        }
        true
    }

    pub fn secs_since_last_frame(&self) -> f32 {
        self.last_frame_at.elapsed().as_secs_f32()
    }

    pub fn is_attached(&self) -> bool {
        self._session.is_some()
    }

    /// Release the current WGC session/pool on a background thread so WinRT teardown
    /// on a dying HWND can never deadlock the video pipeline thread.
    pub fn detach(&mut self) {
        let session = self._session.take();
        let pool = self.frame_pool.take();
        let item = self._item.take();
        let prev_frame = self.prev_wgc_frame.take();
        self.attached_hwnd = None;
        self.closed.store(false, Ordering::Relaxed);
        if session.is_some() || pool.is_some() || item.is_some() || prev_frame.is_some() {
            std::thread::spawn(move || {
                if let Some(f) = prev_frame {
                    let _ = f.Close();
                }
                if let Some(s) = session {
                    let _ = s.Close();
                }
                if let Some(p) = pool {
                    while let Ok(frame) = p.TryGetNextFrame() {
                        let _ = frame.Close();
                    }
                    let _ = p.Close();
                }
                drop(item);
            });
        }
    }

    fn ensure_video_processor(&mut self, src_w: u32, src_h: u32) -> Result<()> {
        let key = (src_w as i32, src_h as i32);
        if key == self.last_src_size {
            return Ok(());
        }
        let (ve, vp) = create_video_processor(
            &self.video_device,
            &self.video_context,
            src_w,
            src_h,
            self.out_width,
            self.out_height,
            self.fps,
        )?;
        let mut new_views = Vec::with_capacity(self.nv12_textures.len());
        for tex in &self.nv12_textures {
            new_views.push(create_output_view(&self.video_device, tex, &ve)?);
        }
        self.video_enum = ve;
        self.video_processor = vp;
        self.nv12_output_views = new_views;
        self.last_src_size = key;
        Ok(())
    }

    pub fn current_nv12_texture(&self) -> Option<&ID3D11Texture2D> {
        self.has_frame
            .then(|| &self.nv12_textures[self.nv12_ring_idx])
    }

    /// Upload a CPU-rendered BGRA8 standby frame and convert it on the GPU into the NV12 ring.
    pub fn render_standby_frame(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
    ) -> Result<&ID3D11Texture2D> {
        self.ensure_video_processor(src_w, src_h)?;
        unsafe {
            self.d3d_context.UpdateSubresource(
                &self.standby_tex,
                0,
                None,
                bgra.as_ptr() as *const std::ffi::c_void,
                src_w * 4,
                0,
            );
        }

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &self.standby_tex,
                    &self.video_enum,
                    &in_view_desc,
                    Some(&mut in_view_opt),
                )
                .context("CreateVideoProcessorInputView(standby) failed")?;
        }
        if let Some(in_view) = in_view_opt {
            let next_idx = (self.nv12_ring_idx + 1) % self.nv12_textures.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ..Default::default()
            };
            let blt_res = unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.video_processor,
                    &self.nv12_output_views[next_idx],
                    0,
                    std::slice::from_ref(&stream),
                )
            };
            unsafe {
                let _ = std::mem::ManuallyDrop::take(&mut stream.pInputSurface);
            }
            blt_res.context("VideoProcessorBlt(standby) failed")?;
            unsafe {
                self.d3d_context.Flush();
            }
            self.nv12_ring_idx = next_idx;
            self.last_frame_at = Instant::now();
            self.has_frame = true;
        }

        Ok(&self.nv12_textures[self.nv12_ring_idx])
    }

    /// Reattach WGC capture to a restarted window or monitor without dropping the stream.
    pub fn rebind_target(&mut self, target: &CaptureTarget) -> Result<()> {
        if matches!(target, CaptureTarget::WaitForWindow { .. }) {
            self.detach();
            return Ok(());
        }
        self.detach();

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("Failed to get IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe {
            match *target {
                CaptureTarget::Window { hwnd, .. } => interop
                    .CreateForWindow(HWND(hwnd as *mut _))
                    .context("Failed to reattach WGC capture item for window")?,
                CaptureTarget::Monitor { hmonitor } => interop
                    .CreateForMonitor(HMONITOR(hmonitor as *mut _))
                    .context("Failed to reattach WGC capture item for monitor")?,
                CaptureTarget::WaitForWindow { .. } => unreachable!(),
            }
        };

        let closed_flag = self.closed.clone();
        let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
            closed_flag.store(true, Ordering::Relaxed);
            Ok(())
        }));

        let size = item.Size()?;
        let src_w = size.Width.max(16) as u32;
        let src_h = size.Height.max(16) as u32;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &self.winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            size,
        )
        .context("Failed to create WGC frame pool during rebind")?;

        let session = frame_pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;

        let _ = self.ensure_video_processor(src_w, src_h);

        self._item = Some(item);
        self.frame_pool = Some(frame_pool);
        self._session = Some(session);
        self.attached_hwnd = match *target {
            CaptureTarget::Window { hwnd, .. } => Some(hwnd),
            _ => None,
        };
        Ok(())
    }

    /// Grab the latest frame from WGC (closing older queued frames immediately),
    /// convert BGRA8 -> NV12 on the GPU into the next ring slot, and return it.
    /// When detached (waiting for a restarted window), holds and returns the last NV12 frame.
    pub fn acquire_nv12_texture(&mut self) -> Result<Option<&ID3D11Texture2D>> {
        let mut latest_frame = None;
        if let Some(ref pool) = self.frame_pool {
            while let Ok(frame) = pool.TryGetNextFrame() {
                if let Some(prev) = latest_frame.replace(frame) {
                    let _ = prev.Close();
                }
            }
        }

        if let Some(frame) = latest_frame {
            let content_size = frame.ContentSize()?;
            if (content_size.Width, content_size.Height) != self.last_src_size
                && content_size.Width > 16
                && content_size.Height > 16
            {
                if let Some(ref pool) = self.frame_pool {
                    let _ = pool.Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        3,
                        content_size,
                    );
                }
                let _ = self.ensure_video_processor(
                    content_size.Width as u32,
                    content_size.Height as u32,
                );
            }

            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &src_tex,
                    &self.video_enum,
                    &in_view_desc,
                    Some(&mut in_view_opt),
                )?;
            }

            if let Some(in_view) = in_view_opt {
                let next_idx = (self.nv12_ring_idx + 1) % self.nv12_textures.len();
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                    ..Default::default()
                };
                let blt_res = unsafe {
                    self.video_context.VideoProcessorBlt(
                        &self.video_processor,
                        &self.nv12_output_views[next_idx],
                        0,
                        std::slice::from_ref(&stream),
                    )
                };
                // CRITICAL: Always drop the ManuallyDrop<Option<ID3D11VideoProcessorInputView>>
                // so the COM refcount is released every frame (prevents VRAM leak!).
                unsafe {
                    let _ = std::mem::ManuallyDrop::take(&mut stream.pInputSurface);
                }
                blt_res?;
                unsafe {
                    self.d3d_context.Flush();
                }
                self.nv12_ring_idx = next_idx;
                self.last_frame_at = Instant::now();
                self.has_frame = true;
            }

            // Keep the current WGC frame alive until the next frame arrives (~16.7ms)
            // so DWM cannot overwrite `src_tex` while VideoProcessorBlt is still reading it.
            if let Some(old_frame) = self.prev_wgc_frame.replace(frame) {
                let _ = old_frame.Close();
            }
        }

        if self.has_frame {
            Ok(Some(&self.nv12_textures[self.nv12_ring_idx]))
        } else {
            Ok(None)
        }
    }
}

impl Drop for WgcGpuCapture {
    fn drop(&mut self) {
        self.detach();
    }
}

fn utf16_cstr_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Explicitly select the discrete NVIDIA GPU on Optimus / multi-GPU systems so
/// D3D11 capture textures live on the same adapter LUID as the NVIDIA H.264 MFT.
fn create_preferred_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let mut chosen: Option<(ID3D11Device, ID3D11DeviceContext)> = None;

    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        let mut nvidia_adapter: Option<IDXGIAdapter> = None;
        let mut i = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let name = utf16_cstr_to_string(&desc.Description);
                tracing::info!(
                    "DXGI adapter[{i}]: {name} (vendor=0x{:04x}, luid={:08x}:{:08x}, flags={})",
                    desc.VendorId,
                    desc.AdapterLuid.HighPart,
                    desc.AdapterLuid.LowPart,
                    desc.Flags
                );
                let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if !is_sw && desc.VendorId == 0x10DE && nvidia_adapter.is_none() {
                    if let Ok(base) = adapter.cast::<IDXGIAdapter>() {
                        nvidia_adapter = Some(base);
                    }
                }
            }
            i += 1;
        }

        if let Some(nv_adapter) = nvidia_adapter {
            let mut dev_opt: Option<ID3D11Device> = None;
            let mut ctx_opt: Option<ID3D11DeviceContext> = None;
            let res = unsafe {
                D3D11CreateDevice(
                    &nv_adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    Some(&mut ctx_opt),
                )
            };
            match (res, dev_opt, ctx_opt) {
                (Ok(()), Some(dev), Some(ctx)) => {
                    chosen = Some((dev, ctx));
                }
                (Err(e), _, _) => {
                    tracing::warn!("Failed creating D3D11 device on NVIDIA adapter: {e}; falling back to default");
                }
                _ => {
                    tracing::warn!("D3D11CreateDevice on NVIDIA adapter returned null; falling back to default");
                }
            }
        }
    }

    let (d3d_device, d3d_context) = if let Some(pair) = chosen {
        pair
    } else {
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .context("Failed to create Direct3D 11 hardware device")?;
        }
        let dev = device_opt.ok_or_else(|| anyhow!("D3D11CreateDevice returned null"))?;
        let ctx = context_opt.ok_or_else(|| anyhow!("D3D11 context returned null"))?;
        (dev, ctx)
    };

    if let Ok(dxgi_dev) = d3d_device.cast::<IDXGIDevice>() {
        if let Ok(adapter) = unsafe { dxgi_dev.GetAdapter() } {
            if let Ok(desc) = unsafe { adapter.GetDesc() } {
                let name = utf16_cstr_to_string(&desc.Description);
                tracing::info!(
                    "Active D3D11 adapter: {name} (vendor=0x{:04x}, luid={:08x}:{:08x})",
                    desc.VendorId,
                    desc.AdapterLuid.HighPart,
                    desc.AdapterLuid.LowPart
                );
            }
        }
    }

    Ok((d3d_device, d3d_context))
}

fn create_output_view(
    video_device: &ID3D11VideoDevice,
    nv12_texture: &ID3D11Texture2D,
    video_enum: &ID3D11VideoProcessorEnumerator,
) -> Result<ID3D11VideoProcessorOutputView> {
    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
    unsafe {
        video_device
            .CreateVideoProcessorOutputView(
                nv12_texture,
                video_enum,
                &out_view_desc,
                Some(&mut out_view_opt),
            )
            .context("Failed to create NV12 VideoProcessorOutputView")?;
    }
    out_view_opt.ok_or_else(|| anyhow!("NV12 output view was null"))
}

fn create_video_processor(
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    let fps = fps.max(1);
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        InputWidth: src_w,
        InputHeight: src_h,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        OutputWidth: out_w,
        OutputHeight: out_h,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };

    let enumerator = unsafe {
        video_device
            .CreateVideoProcessorEnumerator(&content_desc)
            .context("Failed to create D3D11VideoProcessorEnumerator")?
    };
    let processor = unsafe {
        video_device
            .CreateVideoProcessor(&enumerator, 0)
            .context("Failed to create D3D11VideoProcessor")?
    };

    // Configure accurate sRGB Full-Range input -> BT.709 Limited-Range NV12 output (Twitch standard)
    let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: 0, // Full-range RGB (0..255)
    };
    let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        // Bit 2 = YCbCr_Matrix (1 = BT.709), Bit 3 = Nominal_Range (0 = 16..235 studio/TV)
        _bitfield: 1 << 2,
    };
    let black = D3D11_VIDEO_COLOR {
        Anonymous: D3D11_VIDEO_COLOR_0 {
            RGBA: D3D11_VIDEO_COLOR_RGBA {
                R: 0.0,
                G: 0.0,
                B: 0.0,
                A: 1.0,
            },
        },
    };
    let (l, t, r, b) = crate::platform::compute_letterbox_rect(src_w, src_h, out_w, out_h);
    let dest_rect = RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };

    unsafe {
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
        video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
        video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
        video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest_rect));
    }

    Ok((enumerator, processor))
}
