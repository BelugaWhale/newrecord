//! Windows Graphics Capture of one window (the game). The OS compositor supplies the frames;
//! nothing is injected into or read from the game process.

use crate::d3d::Gpu;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::Interface;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

pub struct Frame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// QPC time the frame was composed, 100 ns units.
    pub time_hns: i64,
    // Keeps the pool buffer alive until the GPU work using it has been queued.
    _frame: Direct3D11CaptureFrame,
}

pub struct WindowCapture {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    pool_size: SizeInt32,
    closed: Arc<AtomicBool>,
    pub recreated: bool,
}

impl WindowCapture {
    pub fn new(gpu: &Gpu, hwnd: HWND, cursor: bool, max_fps: u32) -> Result<Self> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd).context("capture item for window")?;
            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(cursor);
            // Windows 11: no yellow capture border. Older builds ignore this.
            let _ = session.SetIsBorderRequired(false);
            // Windows 11 24H2+: cap how often frames are produced (twice the output rate keeps it smooth).
            if max_fps > 0 {
                let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / (max_fps as i64 * 2) });
            }
            let closed = Arc::new(AtomicBool::new(false));
            let c2 = closed.clone();
            item.Closed(&TypedEventHandler::new(move |_, _| {
                c2.store(true, Ordering::SeqCst);
                Ok(())
            }))?;
            session.StartCapture()?;
            Ok(Self { _item: item, pool, session, device, pool_size: size, closed, recreated: false })
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// The newest frame since the last call, if the window produced one.
    pub fn latest(&mut self) -> Result<Option<Frame>> {
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(f) => {
                    if let Some(old) = newest.replace(f) {
                        let _ = old.Close();
                    }
                }
                Err(_) => break,
            }
        }
        let Some(frame) = newest else { return Ok(None) };
        let content = frame.ContentSize()?;
        if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height {
            // Window resized: recreate the pool at the new size; this frame is still usable.
            self.pool_size = content;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content)?;
            self.recreated = true;
        }
        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let time_hns = frame.SystemRelativeTime().map(|t| t.Duration).unwrap_or(0);
        Ok(Some(Frame {
            texture,
            width: content.Width.max(2) as u32,
            height: content.Height.max(2) as u32,
            time_hns,
            _frame: frame,
        }))
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
