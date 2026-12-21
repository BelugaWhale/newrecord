//! D3D11 device and the GPU colour converter/scaler (video processor: BGRA source -> NV12 output).

use anyhow::{anyhow, Context, Result};
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext,
    pub adapter_name: String,
}

/// A graphics card.
pub struct Adapter {
    adapter: IDXGIAdapter1,
    pub name: String,
    vendor: u32,
    pub luid: i64,
}

impl Adapter {
    pub fn nvidia(&self) -> bool {
        self.vendor == 0x10DE
    }
}

impl Gpu {
    /// The PC's graphics cards: NVIDIA first (NVENC), then the fastest, as Windows ranks them.
    pub fn adapters() -> Result<Vec<Adapter>> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let ranked = factory.cast::<IDXGIFactory6>().ok();
            let mut all = Vec::new();
            for i in 0.. {
                let a: windows::core::Result<IDXGIAdapter1> = match &ranked {
                    Some(f) => f.EnumAdapterByGpuPreference(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE),
                    None => factory.EnumAdapters1(i),
                };
                let Ok(adapter) = a else { break };
                let d = adapter.GetDesc1()?;
                if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let name = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string();
                all.push(Adapter { adapter, name, vendor: d.VendorId, luid: (d.AdapterLuid.HighPart as i64) << 32 | d.AdapterLuid.LowPart as i64 });
            }
            all.sort_by_key(|a| !a.nvidia());
            Ok(all)
        }
    }

    /// Creates a device on the graphics card this PC records with (`encoder::support`), else the first.
    pub fn new() -> Result<Self> {
        let luid = crate::encoder::support().luid;
        let all = Self::adapters()?;
        let a = all.iter().find(|a| Some(a.luid) == luid).or(all.first()).ok_or_else(|| anyhow!("no GPU adapter found"))?;
        Self::on(a)
    }

    pub fn on(a: &Adapter) -> Result<Self> {
        unsafe {
            let (adapter, adapter_name) = (&a.adapter, a.name.clone());
            let mut device = None;
            let mut context = None;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device: ID3D11Device = device.unwrap();
            let context: ID3D11DeviceContext = context.unwrap();
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            Ok(Self { device, context, video_device, video_context, adapter_name })
        }
    }

    pub fn create_nv12(&self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        self.nv12(w, h, D3D11_BIND_RENDER_TARGET)
    }

    /// One that other devices' encoders read too (AMD, Intel).
    pub fn create_nv12_shared(&self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        self.nv12(w, h, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)
    }

    fn nv12(&self, w: u32, h: u32, bind: D3D11_BIND_FLAG) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        Ok(tex.unwrap())
    }
}

/// Scales and converts captured BGRA frames into NV12 textures for the encoder, in one GPU pass.
pub struct Converter {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    /// Input views keyed by texture pointer (Windows Graphics Capture reuses a small pool of textures).
    views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    last_src: (u32, u32),
}

impl Converter {
    pub fn new(gpu: &Gpu, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = gpu.video_device.CreateVideoProcessorEnumerator(&desc).context("video processor enumerator")?;
            let processor = gpu.video_device.CreateVideoProcessor(&enumerator, 0).context("video processor")?;
            let vc = &gpu.video_context;
            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let full = RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 };
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
            // Black background for letterboxing (Y=16, Cb=Cr=128 in studio range).
            let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 0.0625, Cb: 0.5, Cr: 0.5, A: 1.0 } } };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
            if let Ok(vc1) = vc.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            } else {
                // Usage=0, RGB full range, BT.709 matrix, studio YCbCr range.
                let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b0000_0010 };
                let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b0000_0110 };
                vc.VideoProcessorSetStreamColorSpace(&processor, 0, &cs_in);
                vc.VideoProcessorSetOutputColorSpace(&processor, &cs_out);
            }
            Ok(Self { enumerator, processor, in_w, in_h, out_w, out_h, views: Vec::new(), last_src: (0, 0) })
        }
    }

    pub fn input_size(&self) -> (u32, u32) {
        (self.in_w, self.in_h)
    }

    pub fn output_view(&self, gpu: &Gpu, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut view = None;
        unsafe { gpu.video_device.CreateVideoProcessorOutputView(tex, &self.enumerator, &desc, Some(&mut view))? };
        Ok(view.unwrap())
    }

    fn input_view(&mut self, gpu: &Gpu, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let key = tex.as_raw() as usize;
        if let Some((_, v)) = self.views.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut view = None;
        unsafe { gpu.video_device.CreateVideoProcessorInputView(tex, &self.enumerator, &desc, Some(&mut view))? };
        let view = view.unwrap();
        if self.views.len() >= 6 {
            self.views.remove(0);
        }
        self.views.push((key, view.clone()));
        Ok(view)
    }

    /// Forget cached input views (call when the capture pool is recreated).
    pub fn reset_views(&mut self) {
        self.views.clear();
    }

    /// Draws the `src_w`x`src_h` top-left area of `src` into `dst`, scaled to fit with letterboxing.
    pub fn convert(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, src_w: u32, src_h: u32, dst: &ID3D11VideoProcessorOutputView) -> Result<()> {
        let view = self.input_view(gpu, src)?;
        unsafe {
            let vc = &gpu.video_context;
            if self.last_src != (src_w, src_h) {
                self.last_src = (src_w, src_h);
                let s = RECT { left: 0, top: 0, right: src_w as i32, bottom: src_h as i32 };
                vc.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&s));
                // Fit inside the output keeping the aspect ratio; even coordinates for NV12.
                let (ow, oh) = (self.out_w as f64, self.out_h as f64);
                let scale = (ow / src_w.max(1) as f64).min(oh / src_h.max(1) as f64);
                let dw = ((src_w as f64 * scale) as i32) & !1;
                let dh = ((src_h as f64 * scale) as i32) & !1;
                let dx = ((self.out_w as i32 - dw) / 2) & !1;
                let dy = ((self.out_h as i32 - dh) / 2) & !1;
                let d = RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh };
                vc.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&d));
            }
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let streams = [stream];
            let r = vc.VideoProcessorBlt(&self.processor, dst, 0, &streams);
            let [mut s] = streams;
            ManuallyDrop::drop(&mut s.pInputSurface);
            r.context("VideoProcessorBlt")?;
        }
        Ok(())
    }
}
