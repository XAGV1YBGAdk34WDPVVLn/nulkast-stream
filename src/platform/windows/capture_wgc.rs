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
use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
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
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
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

/// 6-slot NV12 ring (~18.6 MB VRAM at 1080p) so NVENC's 2-B-frame reorder buffer
/// (up to 4 in-flight textures) never collides with or double-maps an active slot.
const NV12_RING_LEN: usize = 6;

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
    _standby_video_enum: ID3D11VideoProcessorEnumerator,
    standby_video_processor: ID3D11VideoProcessor,
    standby_nv12_output_views: Vec<ID3D11VideoProcessorOutputView>,
    standby_input_view: ID3D11VideoProcessorInputView,
    input_view_cache: Vec<(usize, ID3D11VideoProcessorInputView)>,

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
    closed_token: Option<EventRegistrationToken>,
    attached_hwnd: Option<isize>,
    detach_done_rx: Option<crossbeam_channel::Receiver<()>>,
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

        let (
            item_opt,
            frame_pool_opt,
            session_opt,
            closed,
            closed_token,
            attached_hwnd,
            src_w,
            src_h,
            last_src_size,
        ) = open_capture_target(&winrt_device, target, fps)?;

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
            MiscFlags: 0,
        };
        let mut nv12_textures = Vec::with_capacity(NV12_RING_LEN);
        let mut nv12_output_views = Vec::with_capacity(NV12_RING_LEN);
        for _ in 0..NV12_RING_LEN {
            let mut nv12_tex_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d_device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt))
                    .context("Failed to create NV12 output GPU texture")?;
            }
            let tex = nv12_tex_opt.ok_or_else(|| anyhow!("NV12 texture was null"))?;
            let ov = create_output_view(&video_device, &tex, &video_enum)?;
            nv12_textures.push(tex);
            nv12_output_views.push(ov);
        }

        // Dedicated VideoProcessor for standby frames so standby <-> game transitions never
        // tear down and recreate the capture VideoProcessor/views.
        let (standby_video_enum, standby_video_processor) = create_video_processor(
            &video_device,
            &video_context,
            crate::standby::STANDBY_WIDTH,
            crate::standby::STANDBY_HEIGHT,
            out_width,
            out_height,
            fps,
        )?;
        let mut standby_nv12_output_views = Vec::with_capacity(NV12_RING_LEN);
        for tex in &nv12_textures {
            standby_nv12_output_views.push(create_output_view(
                &video_device,
                tex,
                &standby_video_enum,
            )?);
        }
        let standby_in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut standby_in_opt: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    &standby_tex,
                    &standby_video_enum,
                    &standby_in_desc,
                    Some(&mut standby_in_opt),
                )
                .context("CreateVideoProcessorInputView(standby) failed")?;
        }
        let standby_input_view =
            standby_in_opt.ok_or_else(|| anyhow!("Standby VideoProcessorInputView was null"))?;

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
            _standby_video_enum: standby_video_enum,
            standby_video_processor,
            standby_nv12_output_views,
            standby_input_view,
            input_view_cache: Vec::with_capacity(6),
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
            closed_token,
            attached_hwnd,
            detach_done_rx: None,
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
        let closed_token = self.closed_token.take();
        self.input_view_cache.clear();
        unsafe {
            self.d3d_context.Flush();
        }
        self.attached_hwnd = None;
        self.closed.store(false, Ordering::Relaxed);
        if let Some(rx) = self.detach_done_rx.take() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(50));
        }
        if session.is_some() || pool.is_some() || item.is_some() || prev_frame.is_some() {
            let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
            self.detach_done_rx = Some(done_rx);
            let _ = std::thread::Builder::new()
                .name("nk-wgc-detach".to_string())
                .spawn(move || {
                    use windows::Win32::System::WinRT::{
                        RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
                    };
                    unsafe {
                        let _ = RoInitialize(RO_INIT_MULTITHREADED);
                    }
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
                    if let (Some(ref it), Some(tok)) = (&item, closed_token) {
                        let _ = it.RemoveClosed(tok);
                    }
                    drop(item);
                    unsafe {
                        RoUninitialize();
                    }
                    let _ = done_tx.send(());
                });
        }
    }

    fn ensure_video_processor(&mut self, src_w: u32, src_h: u32) -> Result<()> {
        let key = (src_w as i32, src_h as i32);
        if key == self.last_src_size {
            return Ok(());
        }
        tracing::info!(
            "WGC source resolution changed: {}x{} -> {}x{} (output {}x{})",
            self.last_src_size.0,
            self.last_src_size.1,
            src_w,
            src_h,
            self.out_width,
            self.out_height
        );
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
        self.input_view_cache.clear();
        unsafe {
            self.d3d_context.Flush();
        }
        self.last_src_size = key;
        Ok(())
    }

    pub fn has_nv12_frame(&self) -> bool {
        self.has_frame
    }

    /// Copy the most recent NV12 texture into the next ring slot on the GPU (<0.05 ms)
    /// so repeated/standby frames still hand NVENC a distinct, unmapped surface when
    /// B-frame reordering holds prior slots in flight.
    pub fn duplicate_current_nv12(&mut self) -> Option<&ID3D11Texture2D> {
        if !self.has_frame {
            return None;
        }
        let prev_idx = self.nv12_ring_idx;
        let next_idx = (prev_idx + 1) % self.nv12_textures.len();
        unsafe {
            self.d3d_context
                .CopyResource(&self.nv12_textures[next_idx], &self.nv12_textures[prev_idx]);
            self.d3d_context.Flush();
        }
        self.nv12_ring_idx = next_idx;
        Some(&self.nv12_textures[self.nv12_ring_idx])
    }

    /// Blit a BGRA8 GPU texture into the next NV12 ring slot using a pointer-keyed
    /// `ID3D11VideoProcessorInputView` cache (0 steady-state COM allocations/sec).
    fn blt_to_next_nv12(
        &mut self,
        src_tex: &ID3D11Texture2D,
        label: &'static str,
    ) -> Result<&ID3D11Texture2D> {
        let key = src_tex.as_raw() as usize;
        let in_view = if let Some((_, cached)) =
            self.input_view_cache.iter().find(|(k, _)| *k == key)
        {
            cached.clone()
        } else {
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
                        src_tex,
                        &self.video_enum,
                        &in_view_desc,
                        Some(&mut in_view_opt),
                    )
                    .with_context(|| format!("CreateVideoProcessorInputView({label}) failed"))?;
            }
            let view =
                in_view_opt.ok_or_else(|| anyhow!("VideoProcessorInputView({label}) was null"))?;
            if self.input_view_cache.len() >= 8 {
                self.input_view_cache.clear();
            }
            self.input_view_cache.push((key, view.clone()));
            view
        };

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
        blt_res.with_context(|| format!("VideoProcessorBlt({label}) failed"))?;
        unsafe {
            self.d3d_context.Flush();
        }
        self.nv12_ring_idx = next_idx;
        self.last_frame_at = Instant::now();
        self.has_frame = true;
        Ok(&self.nv12_textures[self.nv12_ring_idx])
    }

    /// Upload a CPU-rendered BGRA8 standby frame and convert it on the GPU into the NV12 ring.
    pub fn render_standby_frame(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
    ) -> Result<&ID3D11Texture2D> {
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
        if src_w == crate::standby::STANDBY_WIDTH && src_h == crate::standby::STANDBY_HEIGHT {
            let next_idx = (self.nv12_ring_idx + 1) % self.nv12_textures.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.standby_input_view.clone())),
                ..Default::default()
            };
            let blt_res = unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.standby_video_processor,
                    &self.standby_nv12_output_views[next_idx],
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
            return Ok(&self.nv12_textures[self.nv12_ring_idx]);
        }

        self.ensure_video_processor(src_w, src_h)?;
        let tex = self.standby_tex.clone();
        self.blt_to_next_nv12(&tex, "standby")
    }

    /// Reattach WGC capture to a restarted window or monitor without dropping the stream.
    pub fn rebind_target(&mut self, target: &CaptureTarget) -> Result<()> {
        self.detach();
        if let Some(rx) = self.detach_done_rx.take() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(250));
        }
        if matches!(target, CaptureTarget::WaitForWindow { .. }) {
            return Ok(());
        }
        let (
            item_opt,
            frame_pool_opt,
            session_opt,
            closed,
            closed_token,
            attached_hwnd,
            src_w,
            src_h,
            _,
        ) = open_capture_target(&self.winrt_device, target, self.fps)?;
        let _ = self.ensure_video_processor(src_w, src_h);
        self._item = item_opt;
        self.frame_pool = frame_pool_opt;
        self._session = session_opt;
        self.closed = closed;
        self.closed_token = closed_token;
        self.attached_hwnd = attached_hwnd;
        Ok(())
    }

    /// Grab the latest frame from WGC (closing older queued frames immediately),
    /// convert BGRA8 -> NV12 on the GPU into the next ring slot, and return `(texture, is_new_frame)`.
    /// When no new WGC frame arrived on this tick, duplicates the last NV12 frame into a fresh
    /// ring slot so NVENC's B-frame reorder queue never double-maps an in-flight surface.
    pub fn acquire_nv12_texture(&mut self) -> Result<Option<(&ID3D11Texture2D, bool)>> {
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
                self.ensure_video_processor(
                    content_size.Width as u32,
                    content_size.Height as u32,
                )?;
                // Drop this pre-resize frame (still backed by the old pool dimensions) and
                // hold the previous clean NV12 frame for 1 tick until the recreated pool delivers.
                let _ = frame.Close();
                return Ok(self.duplicate_current_nv12().map(|t| (t, false)));
            }

            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let _ = self.blt_to_next_nv12(&src_tex, "wgc")?;

            // Keep the current WGC frame alive until the next frame arrives (~16.7ms)
            // so DWM cannot overwrite `src_tex` while VideoProcessorBlt is still reading it.
            if let Some(old_frame) = self.prev_wgc_frame.replace(frame) {
                let _ = old_frame.Close();
            }
            return Ok(Some((&self.nv12_textures[self.nv12_ring_idx], true)));
        }

        Ok(self.duplicate_current_nv12().map(|t| (t, false)))
    }
}

impl Drop for WgcGpuCapture {
    fn drop(&mut self) {
        self.detach();
        if let Some(rx) = self.detach_done_rx.take() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }
}

#[allow(clippy::type_complexity)]
fn open_capture_target(
    winrt_device: &IDirect3DDevice,
    target: &CaptureTarget,
    fps: u32,
) -> Result<(
    Option<GraphicsCaptureItem>,
    Option<Direct3D11CaptureFramePool>,
    Option<GraphicsCaptureSession>,
    Arc<AtomicBool>,
    Option<EventRegistrationToken>,
    Option<isize>,
    u32,
    u32,
    (i32, i32),
)> {
    if matches!(target, CaptureTarget::WaitForWindow { .. }) {
        let sw = crate::standby::STANDBY_WIDTH;
        let sh = crate::standby::STANDBY_HEIGHT;
        return Ok((
            None,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            sw,
            sh,
            (sw as i32, sh as i32),
        ));
    }

    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("Failed to get IGraphicsCaptureItemInterop factory")?;
    let (item, attached_hwnd): (GraphicsCaptureItem, Option<isize>) = unsafe {
        match *target {
            CaptureTarget::Window { hwnd, .. } => (
                interop
                    .CreateForWindow(HWND(hwnd as *mut _))
                    .context("Failed to create WGC capture item for window (is it minimized or closed?)")?,
                Some(hwnd),
            ),
            CaptureTarget::Monitor { hmonitor } => (
                interop
                    .CreateForMonitor(HMONITOR(hmonitor as *mut _))
                    .context("Failed to create WGC capture item for monitor")?,
                None,
            ),
            CaptureTarget::WaitForWindow { .. } => unreachable!(),
        }
    };

    let closed = Arc::new(AtomicBool::new(false));
    let closed_flag = closed.clone();
    let closed_token = item
        .Closed(&TypedEventHandler::new(move |_, _| {
            closed_flag.store(true, Ordering::Relaxed);
            Ok(())
        }))
        .ok();

    let size = item.Size()?;
    let sw = size.Width.max(16) as u32;
    let sh = size.Height.max(16) as u32;

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        3,
        size,
    )
    .context("Failed to create WGC Direct3D11CaptureFramePool")?;

    let session = frame_pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsBorderRequired(false);
    // Keep DWM capture above target stream FPS across 60/120/144/165/240/360 Hz panels
    // (1/fps sits right on 4x240Hz / 1x60Hz VBlank edges and causes DWM to drop to 48/30fps)
    let min_interval = windows::Foundation::TimeSpan {
        Duration: crate::platform::wgc_min_update_interval_100ns(fps),
    };
    let _ = session.SetMinUpdateInterval(min_interval);
    session.StartCapture()?;

    Ok((
        Some(item),
        Some(frame_pool),
        Some(session),
        closed,
        closed_token,
        attached_hwnd,
        sw,
        sh,
        (size.Width, size.Height),
    ))
}

fn utf16_cstr_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Select the best discrete hardware GPU (NVIDIA RTX, AMD Radeon RX, Intel Arc)
/// via `select_preferred_adapter` so D3D11 capture textures share the same adapter
/// LUID as NVENC / AMF / MFT with zero cross-PCIe copies.
fn create_preferred_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let mut chosen: Option<(ID3D11Device, ID3D11DeviceContext)> = None;

    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        let mut candidates: Vec<crate::platform::AdapterCandidate> = Vec::new();
        let mut adapters: Vec<(u32, IDXGIAdapter)> = Vec::new();
        let mut i = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let name = utf16_cstr_to_string(&desc.Description);
                let vram_bytes = desc.DedicatedVideoMemory as u64;
                let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                tracing::info!(
                    "DXGI adapter[{i}]: {name} (vendor=0x{:04x}, vram={}MB, luid={:08x}:{:08x}, flags={})",
                    desc.VendorId,
                    vram_bytes / (1024 * 1024),
                    desc.AdapterLuid.HighPart,
                    desc.AdapterLuid.LowPart,
                    desc.Flags
                );
                if let Ok(base) = adapter.cast::<IDXGIAdapter>() {
                    candidates.push(crate::platform::AdapterCandidate {
                        index: i,
                        name,
                        vendor_id: desc.VendorId,
                        dedicated_vram_bytes: vram_bytes,
                        is_software: is_sw,
                    });
                    adapters.push((i, base));
                }
            }
            i += 1;
        }

        let adapter_override = std::env::var("NULKAST_ADAPTER").ok();
        if let Some(best_idx) =
            crate::platform::select_preferred_adapter(&candidates, adapter_override.as_deref())
        {
            if let Some((_, best_adapter)) = adapters.into_iter().find(|(idx, _)| *idx == best_idx)
            {
                let mut dev_opt: Option<ID3D11Device> = None;
                let mut ctx_opt: Option<ID3D11DeviceContext> = None;
                let res = unsafe {
                    D3D11CreateDevice(
                        &best_adapter,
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
                        tracing::warn!(
                            "Failed creating D3D11 device on adapter[{best_idx}]: {e}; falling back to default"
                        );
                    }
                    _ => {
                        tracing::warn!(
                            "D3D11CreateDevice on adapter[{best_idx}] returned null; falling back to default"
                        );
                    }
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
    let src_rect = RECT {
        left: 0,
        top: 0,
        right: src_w as i32,
        bottom: src_h as i32,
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
        video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
        video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest_rect));
    }

    Ok((enumerator, processor))
}
