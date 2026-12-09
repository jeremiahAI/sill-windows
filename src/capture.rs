use crate::{payloads::StreamSource, sizer};
use anyhow::{Context, Result, ensure};
use windows::{
    Graphics::SizeInt32,
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::*,
        Graphics::{Direct3D::*, Direct3D11::*, Dxgi::*},
        System::WinRT::{Direct3D11::*, Graphics::Capture::*, *},
    },
    core::{IInspectable, Interface},
};

pub fn initialize() -> Result<()> {
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    Ok(())
}
#[derive(Clone)]
pub struct Device {
    pub d3d: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub winrt: IDirect3DDevice,
}
impl Device {
    pub fn new() -> Result<Self> {
        Self::with_adapter(None)
    }
    pub fn with_adapter(adapter: Option<&IDXGIAdapter>) -> Result<Self> {
        unsafe {
            let mut d3d = None;
            let mut context = None;
            D3D11CreateDevice(
                adapter,
                if adapter.is_some() {
                    D3D_DRIVER_TYPE_UNKNOWN
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut context),
            )?;
            let d3d = d3d.context("D3D11 device")?;
            let context = context.context("D3D11 context")?;
            let multithread: ID3D11Multithread = context.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            let dxgi: IDXGIDevice = d3d.cast()?;
            let inspectable: IInspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?;
            let winrt = inspectable.cast()?;
            Ok(Self {
                d3d,
                context,
                winrt,
            })
        }
    }
    pub fn upload_bgra(&self, width: u32, height: u32, bytes: &[u8]) -> Result<Frame> {
        ensure!(
            width > 0 && height > 0 && bytes.len() == width as usize * height as usize * 4,
            "BGRA upload length"
        );
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: width * 4,
            ..Default::default()
        };
        let mut texture = None;
        unsafe {
            self.d3d
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))?;
        }
        Ok(Frame {
            texture: texture.context("BGRA texture")?,
            width,
            height,
            capture_time: None,
        })
    }
    pub fn copy(&self, texture: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            desc.BindFlags =
                D3D11_BIND_SHADER_RESOURCE.0 as u32 | D3D11_BIND_RENDER_TARGET.0 as u32;
            desc.MiscFlags = 0;
            desc.CPUAccessFlags = 0;
            desc.Usage = D3D11_USAGE_DEFAULT;
            let mut copy = None;
            self.d3d.CreateTexture2D(&desc, None, Some(&mut copy))?;
            let copy = copy.context("copy texture")?;
            self.context.CopyResource(&copy, texture);
            Ok(copy)
        }
    }
    pub fn rgba(
        &self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<image::RgbaImage> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        let (width, height) = (width.min(desc.Width), height.min(desc.Height));
        let mut bgra = self.bgra(texture, width, height, &mut None)?;
        for p in bgra.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        image::RgbaImage::from_raw(width, height, bgra).context("RGBA dimensions")
    }
    /// Read back BGRA with a caller-owned staging texture reused at a stable size.
    pub fn bgra(
        &self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
        staging: &mut Option<ID3D11Texture2D>,
    ) -> Result<Vec<u8>> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            ensure!(
                width <= desc.Width && height <= desc.Height,
                "readback dimensions"
            );
            if staging.as_ref().is_none_or(|t| {
                let mut old = D3D11_TEXTURE2D_DESC::default();
                t.GetDesc(&mut old);
                old.Width != desc.Width || old.Height != desc.Height || old.Format != desc.Format
            }) {
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                *staging = None;
                self.d3d.CreateTexture2D(&desc, None, Some(staging))?;
            }
            let staging = staging.as_ref().context("staging texture")?;
            self.context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut bgra = vec![0; width as usize * height as usize * 4];
            for row in 0..height as usize {
                let src = std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(row * mapped.RowPitch as usize),
                    width as usize * 4,
                );
                bgra[row * width as usize * 4..(row + 1) * width as usize * 4].copy_from_slice(src);
            }
            self.context.Unmap(staging, 0);
            Ok(bgra)
        }
    }
}
pub struct Capture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pub size: SizeInt32,
    window: Option<u32>,
}
pub struct Frame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub capture_time: Option<f64>,
}
impl Capture {
    pub fn new(device: &Device, source: StreamSource) -> Result<Self> {
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe {
            match source {
                StreamSource::Window { id } => interop.CreateForWindow(sizer::hwnd(id))?,
                StreamSource::Desktop {} => {
                    interop.CreateForMonitor(windows::Win32::Graphics::Gdi::HMONITOR(
                        crate::displays::selected()?.handle as *mut _,
                    ))?
                }
                StreamSource::None {} => anyhow::bail!("no capture source"),
            }
        };
        let size = item.Size()?;
        ensure!(size.Width > 0 && size.Height > 0, "empty capture source");
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        if let Err(e) = session.SetIsBorderRequired(false) {
            tracing::debug!("capture border setting unavailable: {e}");
        }
        session.StartCapture()?;
        Ok(Self {
            item,
            pool,
            session,
            size,
            window: match source {
                StreamSource::Window { id } => Some(id),
                _ => None,
            },
        })
    }
    pub fn next(&mut self, device: &Device) -> Result<Option<Frame>> {
        let frame = match self.pool.TryGetNextFrame() {
            Ok(frame) => frame,
            Err(e) => {
                if matches!(e.code().0, 0 | -2147483638 | -2147467261) {
                    return Ok(None);
                } else {
                    return Err(e.into());
                }
            }
        };
        let size = frame.ContentSize()?;
        if size.Width <= 0 || size.Height <= 0 {
            frame.Close()?;
            return Ok(None);
        }
        let surface = frame.Surface()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let now = crate::media_clock::monotonic()?;
        let capture_time = Some(crate::media_clock::capture_time(
            frame
                .SystemRelativeTime()
                .map(|t| t.Duration as f64 / 10_000_000.)
                .unwrap_or(now),
            now,
        ));
        let copy = device.copy(&texture)?;
        frame.Close()?;
        // Keep the frame when the window changed size: a static window may never
        // draw again, so dropping it here would leave the stream black.
        let width = size.Width.min(self.size.Width) as u32;
        let height = size.Height.min(self.size.Height) as u32;
        if size != self.size {
            self.pool.Recreate(
                &device.winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            self.size = size;
            if let Some(id) = self.window {
                sizer::repaint(id);
            }
        }
        Ok(Some(Frame {
            texture: copy,
            capture_time,
            width,
            height,
        }))
    }
    pub fn closed(&self) -> bool {
        self.item.Size().is_err()
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
pub fn thumbnail(device: &Device, id: u32, host: &crate::session::Host) -> Result<Vec<u8>> {
    ensure!(!host.lock_snapshot().reading.protected(), "PC locked");
    let mut capture = Capture::new(device, StreamSource::Window { id })?;
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_millis(180) {
        ensure!(!host.lock_snapshot().reading.protected(), "PC locked");
        if let Some(frame) = capture.next(device)? {
            return crate::catalog::jpeg(image::DynamicImage::ImageRgba8(device.rgba(
                &frame.texture,
                frame.width,
                frame.height,
            )?));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    anyhow::bail!("thumbnail capture timed out")
}
