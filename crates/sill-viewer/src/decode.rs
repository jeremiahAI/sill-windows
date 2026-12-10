//! FFmpeg 8.1 HEVC on the viewer's D3D11 device. CPU readback is only for PNG.
use crate::{
    ffmpeg::{self, AVD3D11VADeviceContext, sys::*},
    video::{Decoder, Parameters, Rgba},
};
use anyhow::{Context, Result, bail, ensure};
use std::ptr::{null, null_mut};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::{Common::DXGI_FORMAT_NV12, IDXGIDevice},
        },
    },
    core::Interface,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Hw,
    Sw,
}
impl std::str::FromStr for Mode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "hw" => Ok(Self::Hw),
            "sw" => Ok(Self::Sw),
            _ => bail!("decoder must be auto|hw|sw"),
        }
    }
}
#[derive(Clone)]
pub struct Device {
    pub d3d: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter: String,
}
impl Device {
    pub fn new() -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let d3d = device.context("D3D11 device")?;
            let context = context.context("D3D11 context")?;
            let multithread: ID3D11Multithread = context.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            let dxgi: IDXGIDevice = d3d.cast()?;
            let adapter = dxgi.GetAdapter()?.GetDesc()?;
            let end = adapter
                .Description
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(adapter.Description.len());
            Ok(Self {
                d3d,
                context,
                adapter: String::from_utf16_lossy(&adapter.Description[..end]),
            })
        }
    }
    pub fn supports_hevc(&self) -> Result<bool> {
        unsafe {
            let video: ID3D11VideoDevice = self.d3d.cast()?;
            for i in 0..video.GetVideoDecoderProfileCount() {
                let profile = video.GetVideoDecoderProfile(i)?;
                if profile == D3D11_DECODER_PROFILE_HEVC_VLD_MAIN
                    && video
                        .CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12)?
                        .as_bool()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
    fn ffmpeg(&self) -> Result<*mut AVBufferRef> {
        unsafe {
            let mut reference = av_hwdevice_ctx_alloc(AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
            ensure!(!reference.is_null(), "allocate D3D11VA device");
            let ctx = (*reference).data.cast::<AVHWDeviceContext>();
            let hw = (*ctx).hwctx.cast::<AVD3D11VADeviceContext>();
            // into_raw transfers ONE AddRef to FFmpeg, which releases the interface.
            // Other fields and lock callbacks stay zero: FFmpeg fills them on init,
            // including its recursive lock. The renderer shares our original device.
            (*hw).device = self.d3d.clone().into_raw();
            let result = av_hwdevice_ctx_init(reference);
            if let Err(e) = ffmpeg::check(result) {
                av_buffer_unref(&mut reference);
                return Err(e);
            }
            Ok(reference)
        }
    }
}
unsafe extern "C" fn hardware_format(
    _: *mut AVCodecContext,
    formats: *const AVPixelFormat,
) -> AVPixelFormat {
    unsafe {
        let mut f = formats;
        while *f != AVPixelFormat::AV_PIX_FMT_NONE {
            if *f == AVPixelFormat::AV_PIX_FMT_D3D11 {
                return *f;
            }
            f = f.add(1);
        }
        AVPixelFormat::AV_PIX_FMT_NONE
    }
}
/// Keep this owning AVFrame reference alive while rendering its texture:
/// a COM reference alone does not reserve a slice in FFmpeg's texture pool.
pub struct DecodedFrame {
    frame: *mut AVFrame,
}
impl Drop for DecodedFrame {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.frame);
        }
    }
}
impl DecodedFrame {
    pub fn texture(&self) -> Option<(ID3D11Texture2D, u32)> {
        unsafe {
            if (*self.frame).format != AVPixelFormat::AV_PIX_FMT_D3D11 as i32 {
                return None;
            }
            let texture =
                ID3D11Texture2D::from_raw_borrowed(&(*self.frame).data[0].cast())?.clone();
            Some((texture, (*self.frame).data[1] as usize as u32))
        }
    }
    /// Software output converted to tightly packed NV12 without an RGBA round trip.
    pub fn nv12(&self) -> Result<Vec<u8>> {
        unsafe {
            let f = &*self.frame;
            ensure!(
                f.width > 0
                    && f.height > 0
                    && f.width <= 16384
                    && f.height <= 16384
                    && f.width % 2 == 0
                    && f.height % 2 == 0,
                "NV12 requires even frame dimensions"
            );
            let format = match f.format {
                n if n == AVPixelFormat::AV_PIX_FMT_NV12 as i32 => AVPixelFormat::AV_PIX_FMT_NV12,
                n if n == AVPixelFormat::AV_PIX_FMT_YUV420P as i32 => {
                    AVPixelFormat::AV_PIX_FMT_YUV420P
                }
                // Same planar layout; repack without changing the declared range.
                n if n == AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32 => {
                    AVPixelFormat::AV_PIX_FMT_YUV420P
                }
                _ => bail!("expected software HEVC Main frame"),
            };
            let scaler = sws_getContext(
                f.width,
                f.height,
                format,
                f.width,
                f.height,
                AVPixelFormat::AV_PIX_FMT_NV12,
                SwsFlags::SWS_POINT as i32,
                null_mut(),
                null_mut(),
                null(),
            );
            ensure!(!scaler.is_null(), "create NV12 converter");
            let mut bytes = vec![0; f.width as usize * f.height as usize * 3 / 2];
            let dst = [
                bytes.as_mut_ptr(),
                bytes.as_mut_ptr().add(f.width as usize * f.height as usize),
                null_mut(),
                null_mut(),
            ];
            let strides = [f.width, f.width, 0, 0];
            let rows = sws_scale(
                scaler,
                f.data.as_ptr().cast(),
                f.linesize.as_ptr(),
                0,
                f.height,
                dst.as_ptr(),
                strides.as_ptr(),
            );
            sws_freeContext(scaler);
            ensure!(rows == f.height, "incomplete NV12 conversion");
            Ok(bytes)
        }
    }
    pub fn color_space(&self) -> (bool, bool) {
        unsafe {
            (
                (*self.frame).colorspace == AVColorSpace::AVCOL_SPC_BT709,
                (*self.frame).color_range == AVColorRange::AVCOL_RANGE_JPEG
                    || (*self.frame).format == AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32,
            )
        }
    }
    pub fn size(&self) -> (u32, u32) {
        unsafe { ((*self.frame).width as u32, (*self.frame).height as u32) }
    }
}
pub struct HevcDecoder {
    requested: Mode,
    device: Option<Device>,
    ctx: *mut AVCodecContext,
    frame: *mut AVFrame,
    latest: *mut AVFrame,
    packet: *mut AVPacket,
    parameters: Option<Parameters>,
    hardware: bool,
    last_pts: i64,
}
impl HevcDecoder {
    pub fn new(mode: Mode) -> Result<Self> {
        Self::with_device(mode, Device::new().ok())
    }
    /// The GUI may supply its render device; decoded textures stay on it.
    pub fn with_device(mode: Mode, device: Option<Device>) -> Result<Self> {
        crate::runtime::initialize()?;
        let mut d = Self {
            requested: mode,
            device,
            ctx: null_mut(),
            frame: null_mut(),
            latest: null_mut(),
            packet: null_mut(),
            parameters: None,
            hardware: false,
            last_pts: 0,
        };
        unsafe {
            d.frame = av_frame_alloc();
            d.latest = av_frame_alloc();
            d.packet = av_packet_alloc();
        }
        ensure!(
            !d.frame.is_null() && !d.latest.is_null() && !d.packet.is_null(),
            "FFmpeg allocation failed"
        );
        Ok(d)
    }
    fn open(&mut self, hardware: bool) -> Result<()> {
        unsafe {
            avcodec_free_context(&mut self.ctx);
            let codec = avcodec_find_decoder(AVCodecID::AV_CODEC_ID_HEVC);
            ensure!(!codec.is_null(), "FFmpeg has no HEVC decoder");
            let mut ctx = avcodec_alloc_context3(codec);
            ensure!(!ctx.is_null(), "allocate HEVC context");
            let result = (|| -> Result<()> {
                (*ctx).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
                (*ctx).thread_count = 1;
                (*ctx).thread_type = FF_THREAD_SLICE as i32;
                (*ctx).pkt_timebase = AVRational {
                    num: 1,
                    den: 1_000_000,
                };
                if hardware {
                    (*ctx).hw_device_ctx =
                        self.device.as_ref().context("no D3D11 device")?.ffmpeg()?;
                    (*ctx).get_format = Some(hardware_format);
                }
                ffmpeg::check(avcodec_open2(ctx, codec, null_mut()))
            })();
            if let Err(e) = result {
                avcodec_free_context(&mut ctx);
                return Err(e);
            }
            self.ctx = ctx;
            self.hardware = hardware;
            Ok(())
        }
    }
    pub fn device_lost(&self) -> bool {
        self.device
            .as_ref()
            .is_some_and(|d| unsafe { d.d3d.GetDeviceRemovedReason() }.is_err())
    }
    pub fn latest_frame(&self) -> Option<DecodedFrame> {
        unsafe {
            if (*self.latest).width <= 0 {
                return None;
            }
            let frame = av_frame_clone(self.latest);
            if frame.is_null() {
                None
            } else {
                Some(DecodedFrame { frame })
            }
        }
    }
    fn drain(&mut self) -> Result<usize> {
        let mut count = 0;
        unsafe {
            loop {
                let status = avcodec_receive_frame(self.ctx, self.frame);
                if status == ffmpeg::av_error(ffmpeg::EAGAIN) || status == ffmpeg::AVERROR_EOF {
                    break;
                }
                ffmpeg::check(status)?;
                if (*self.frame).decode_error_flags != 0 {
                    av_frame_unref(self.frame);
                    bail!("HEVC frame corruption");
                }
                av_frame_unref(self.latest);
                av_frame_move_ref(self.latest, self.frame);
                count += 1;
            }
        }
        Ok(count)
    }
    fn feed(&mut self, bytes: &[u8], timestamp: f64) -> Result<usize> {
        ensure!(!self.ctx.is_null(), "decoder has no parameter sets");
        ensure!(
            bytes.len() <= i32::MAX as usize && timestamp.is_finite(),
            "invalid access unit"
        );
        unsafe {
            av_packet_unref(self.packet);
            ffmpeg::check(av_new_packet(self.packet, bytes.len() as i32))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), (*self.packet).data, bytes.len());
            let pts = ((timestamp * 1_000_000.) as i64).max(self.last_pts.saturating_add(1));
            self.last_pts = pts;
            (*self.packet).pts = pts;
            (*self.packet).dts = pts;
            let mut count = 0;
            let mut status = avcodec_send_packet(self.ctx, self.packet);
            if status == ffmpeg::av_error(ffmpeg::EAGAIN) {
                count += self.drain()?;
                status = avcodec_send_packet(self.ctx, self.packet);
            }
            ffmpeg::check(status)?;
            count += self.drain()?;
            Ok(count)
        }
    }
}
impl Decoder for HevcDecoder {
    fn configure(&mut self, p: &Parameters) -> Result<()> {
        if self.parameters.as_ref() == Some(p) && !self.ctx.is_null() {
            return Ok(());
        }
        let supported = self
            .device
            .as_ref()
            .is_some_and(|d| d.supports_hevc().unwrap_or(false));
        let result = if self.requested == Mode::Hw {
            ensure!(supported, "adapter has no HEVC Main NV12 D3D11 decoder");
            self.open(true)
        } else if self.requested == Mode::Auto && supported {
            if self.open(true).is_ok() {
                Ok(())
            } else {
                self.open(false)
            }
        } else {
            self.open(false)
        };
        result?;
        self.parameters = Some(p.clone());
        Ok(())
    }
    fn decode(&mut self, bytes: &[u8], timestamp: f64) -> Result<usize> {
        // Corrupt access units need a keyframe, never a permanent HW -> SW switch.
        // Auto fallback is limited to hardware initialization in configure().
        self.feed(bytes, timestamp)
    }
    fn reset(&mut self) {
        unsafe {
            if !self.ctx.is_null() {
                avcodec_flush_buffers(self.ctx);
            }
        }
    }
    fn rgba(&mut self) -> Result<Rgba> {
        unsafe {
            ensure!((*self.latest).width > 0, "no decoded frame");
            let mut cpu = av_frame_alloc();
            ensure!(!cpu.is_null(), "allocate readback frame");
            let result = (|| {
                let frame = if (*self.latest).format == AVPixelFormat::AV_PIX_FMT_D3D11 as i32 {
                    ffmpeg::check(av_hwframe_transfer_data(cpu, self.latest, 0))?;
                    ffmpeg::check(av_frame_copy_props(cpu, self.latest))?;
                    cpu
                } else {
                    self.latest
                };
                let width = (*frame).width;
                let height = (*frame).height;
                ensure!(
                    width > 0 && height > 0 && width <= 16384 && height <= 16384,
                    "invalid decoded size"
                );
                let format = match (*frame).format {
                    n if n == AVPixelFormat::AV_PIX_FMT_NV12 as i32 => {
                        AVPixelFormat::AV_PIX_FMT_NV12
                    }
                    n if n == AVPixelFormat::AV_PIX_FMT_YUV420P as i32 => {
                        AVPixelFormat::AV_PIX_FMT_YUV420P
                    }
                    n if n == AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32 => {
                        AVPixelFormat::AV_PIX_FMT_YUVJ420P
                    }
                    _ => bail!("expected 8-bit HEVC Main NV12/YUV420P"),
                };
                let scaler = sws_getContext(
                    width,
                    height,
                    format,
                    width,
                    height,
                    AVPixelFormat::AV_PIX_FMT_RGBA,
                    SwsFlags::SWS_BILINEAR as i32,
                    null_mut(),
                    null_mut(),
                    null(),
                );
                ensure!(!scaler.is_null(), "create RGBA converter");
                let result = (|| {
                    let coeff = sws_getCoefficients(
                        if (*frame).colorspace == AVColorSpace::AVCOL_SPC_BT709 {
                            SWS_CS_ITU709 as i32
                        } else {
                            SWS_CS_ITU601 as i32
                        },
                    );
                    ffmpeg::check(sws_setColorspaceDetails(
                        scaler,
                        coeff,
                        i32::from((*frame).color_range == AVColorRange::AVCOL_RANGE_JPEG),
                        coeff,
                        1,
                        0,
                        1 << 16,
                        1 << 16,
                    ))?;
                    let mut bytes = vec![0; width as usize * height as usize * 4];
                    let dst = [bytes.as_mut_ptr(), null_mut(), null_mut(), null_mut()];
                    let strides = [width * 4, 0, 0, 0];
                    let status = sws_scale(
                        scaler,
                        (*frame).data.as_ptr().cast(),
                        (*frame).linesize.as_ptr(),
                        0,
                        height,
                        dst.as_ptr(),
                        strides.as_ptr(),
                    );
                    ffmpeg::check(status)?;
                    ensure!(status == height, "incomplete RGBA conversion");
                    Ok(Rgba {
                        width: width as u32,
                        height: height as u32,
                        bytes,
                    })
                })();
                sws_freeContext(scaler);
                result
            })();
            av_frame_free(&mut cpu);
            result
        }
    }
    fn name(&self) -> &str {
        if self.hardware { "d3d11va" } else { "software" }
    }
    fn adapter(&self) -> &str {
        self.device
            .as_ref()
            .map(|d| d.adapter.as_str())
            .unwrap_or("none (software)")
    }
}
impl Drop for HevcDecoder {
    fn drop(&mut self) {
        unsafe {
            avcodec_free_context(&mut self.ctx);
            av_frame_free(&mut self.frame);
            av_frame_free(&mut self.latest);
            av_packet_free(&mut self.packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_open_never_publishes_an_unopened_context() -> Result<()> {
        crate::runtime::use_cargo_profile_dir_for_tests();
        let mut d = HevcDecoder::with_device(Mode::Sw, None)?;
        let p = Parameters::parse(&[4, 3, 0, 2, 64, 1, 0, 2, 66, 1, 0, 2, 68, 1])?;
        d.configure(&p)?;
        assert!(d.open(true).is_err()); // Fail after allocation, before avcodec_open2.
        assert!(d.ctx.is_null());
        d.reset();
        assert!(d.feed(&[0, 0, 0, 1], 0.).is_err());
        d.configure(&p)?; // Same parameters must retry initialization.
        assert!(!d.ctx.is_null());
        Ok(())
    }
    #[test]
    fn nv12_bounds_and_full_range_repack() -> Result<()> {
        crate::runtime::use_cargo_profile_dir_for_tests();
        crate::runtime::initialize()?;
        unsafe {
            let raw = av_frame_alloc();
            ensure!(!raw.is_null(), "allocate test frame");
            let frame = DecodedFrame { frame: raw };
            (*raw).width = 32768;
            (*raw).height = 2;
            assert!(frame.nv12().is_err());
            (*raw).width = 4;
            (*raw).height = 2;
            (*raw).format = AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32;
            (*raw).color_range = AVColorRange::AVCOL_RANGE_JPEG;
            ffmpeg::check(av_frame_get_buffer(raw, 32))?;
            for y in 0..2 {
                for x in 0..4 {
                    *(*raw).data[0].add(y * (*raw).linesize[0] as usize + x) = [0, 16, 235, 255][x];
                }
            }
            for plane in 1..3 {
                std::ptr::write_bytes((*raw).data[plane], 128, 2);
            }
            assert_eq!(&frame.nv12()?[..8], &[0, 16, 235, 255, 0, 16, 235, 255]);
            assert!(frame.color_space().1);
        }
        Ok(())
    }
}
