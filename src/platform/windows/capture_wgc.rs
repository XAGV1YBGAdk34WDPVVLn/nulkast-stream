//! Zero-copy Windows Graphics Capture (WGC) + Direct3D 11 VideoProcessor
//! BGRA8 -> NV12 (BT.709) GPU color conversion & scaling.
//!
//! Video frames never leave GPU VRAM:
//!   Game/Display (BGRA8 ID3D11Texture2D)
//!     -> D3D11 VideoProcessorBlt (GPU scale + BT.709 RGB->NV12)
//!     -> NV12 ID3D11Texture2D -> NVIDIA NVENC Hardware MFT

use crate::platform::CaptureTarget;
use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

pub struct WgcGpuCapture {
    pub d3d_device: ID3D11Device,
    pub d3d_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    video_enum: ID3D11VideoProcessorEnumerator,
    video_processor: ID3D11VideoProcessor,
    nv12_texture: ID3D11Texture2D,
    nv12_output_view: ID3D11VideoProcessorOutputView,

    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    _session: GraphicsCaptureSession,
    winrt_device: IDirect3DDevice,
    last_src_size: (i32, i32),
    out_width: u32,
    out_height: u32,
    has_frame: bool,
}

impl WgcGpuCapture {
    pub fn new(target: &CaptureTarget, out_width: u32, out_height: u32) -> Result<Self> {
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .context("Failed to create Direct3D 11 hardware device")?;
        }
        let d3d_device = device_opt.ok_or_else(|| anyhow!("D3D11CreateDevice returned null"))?;
        let d3d_context = context_opt.ok_or_else(|| anyhow!("D3D11 context returned null"))?;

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

        // Create GraphicsCaptureItem for Window or Monitor
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("Failed to get IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe {
            match *target {
                CaptureTarget::Window { hwnd, .. } => interop
                    .CreateForWindow(HWND(hwnd as *mut _))
                    .context("Failed to create WGC capture item for window")?,
                CaptureTarget::Monitor { hmonitor } => interop
                    .CreateForMonitor(HMONITOR(hmonitor as *mut _))
                    .context("Failed to create WGC capture item for monitor")?,
            }
        };

        let size = item.Size()?;
        let src_w = size.Width.max(16) as u32;
        let src_h = size.Height.max(16) as u32;

        // 2-frame free-threaded capture pool (minimal VRAM footprint)
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .context("Failed to create WGC Direct3D11CaptureFramePool")?;

        let session = frame_pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;

        // D3D11 VideoProcessor for zero-copy GPU BGRA8 -> NV12 (BT.709) conversion & scaling
        let video_device: ID3D11VideoDevice = d3d_device
            .cast()
            .context("GPU does not expose ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = d3d_context
            .cast()
            .context("GPU does not expose ID3D11VideoContext")?;

        let (video_enum, video_processor) =
            create_video_processor(&video_device, &video_context, src_w, src_h, out_width, out_height)?;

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
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut nv12_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d_device
                .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex_opt))
                .context("Failed to create NV12 output GPU texture")?;
        }
        let nv12_texture = nv12_tex_opt.ok_or_else(|| anyhow!("NV12 texture was null"))?;

        let nv12_output_view = create_output_view(&video_device, &nv12_texture, &video_enum)?;

        Ok(Self {
            d3d_device,
            d3d_context,
            video_device,
            video_context,
            video_enum,
            video_processor,
            nv12_texture,
            nv12_output_view,
            _item: item,
            frame_pool,
            _session: session,
            winrt_device,
            last_src_size: (size.Width, size.Height),
            out_width,
            out_height,
            has_frame: false,
        })
    }

    /// Grab the latest frame from WGC (closing older queued frames immediately),
    /// convert BGRA8 -> NV12 on the GPU, and return the reusable NV12 texture.
    pub fn acquire_nv12_texture(&mut self) -> Result<Option<&ID3D11Texture2D>> {
        let mut latest_frame = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest_frame.replace(frame) {
                let _ = prev.Close();
            }
        }

        if let Some(frame) = latest_frame {
            let content_size = frame.ContentSize()?;
            if (content_size.Width, content_size.Height) != self.last_src_size
                && content_size.Width > 16
                && content_size.Height > 16
            {
                self.last_src_size = (content_size.Width, content_size.Height);
                let _ = self.frame_pool.Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    content_size,
                );
                if let Ok((ve, vp)) = create_video_processor(
                    &self.video_device,
                    &self.video_context,
                    content_size.Width as u32,
                    content_size.Height as u32,
                    self.out_width,
                    self.out_height,
                ) {
                    if let Ok(ov) = create_output_view(&self.video_device, &self.nv12_texture, &ve) {
                        self.video_enum = ve;
                        self.video_processor = vp;
                        self.nv12_output_view = ov;
                    }
                }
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
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                    ..Default::default()
                };
                let blt_res = unsafe {
                    self.video_context.VideoProcessorBlt(
                        &self.video_processor,
                        &self.nv12_output_view,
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
                self.has_frame = true;
            }

            // Immediately return WGC frame slot to the 2-frame capture pool
            let _ = frame.Close();
        }

        if self.has_frame {
            Ok(Some(&self.nv12_texture))
        } else {
            Ok(None)
        }
    }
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
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        InputWidth: src_w,
        InputHeight: src_h,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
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
    unsafe {
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
        video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
    }

    Ok((enumerator, processor))
}
