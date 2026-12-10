use crate::{
    decode::{DecodedFrame, Device},
    interaction::FrameRect,
};
use anyhow::{Context, Result, ensure};
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, RECT, WAIT_OBJECT_0},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        System::Threading::WaitForSingleObject,
    },
    core::Interface,
};

pub struct Renderer {
    video: VideoProcessor,
    chain: IDXGISwapChain2,
    wait: HANDLE,
    flags: DXGI_SWAP_CHAIN_FLAG,
    tearing: bool,
    size: [u32; 2],
}
impl Renderer {
    pub fn new(hwnd: HWND, device: Device) -> Result<Self> {
        unsafe {
            let dxgi: IDXGIDevice = device.d3d.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let tearing = factory.cast::<IDXGIFactory5>().ok().is_some_and(|f| {
                let mut supported = windows::core::BOOL(0);
                f.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&mut supported as *mut windows::core::BOOL).cast(),
                    std::mem::size_of_val(&supported) as u32,
                )
                .is_ok()
                    && supported.as_bool()
            });
            let flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
                | if tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
                } else {
                    DXGI_SWAP_CHAIN_FLAG(0)
                };
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 1,
                Height: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: flags.0 as u32,
                ..Default::default()
            };
            let chain: IDXGISwapChain2 = factory
                .CreateSwapChainForHwnd(&device.d3d, hwnd, &desc, None, None)?
                .cast()?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            chain.SetMaximumFrameLatency(1)?;
            let wait = chain.GetFrameLatencyWaitableObject();
            ensure!(!wait.is_invalid(), "missing DXGI latency handle");
            Ok(Self {
                video: VideoProcessor::new(device),
                chain,
                wait,
                flags,
                tearing,
                size: [1, 1],
            })
        }
    }
    /// Release the flip swapchain, then flush deferred destruction before a
    /// replacement is attached to the same HWND (also used by the device check).
    pub fn retire(self) {
        let context = self.video.device.context.clone();
        unsafe {
            context.ClearState();
        }
        drop(self);
        unsafe {
            context.Flush();
        }
    }
    pub fn present(
        &mut self,
        frame: &DecodedFrame,
        size: [u32; 2],
        fit: bool,
    ) -> Result<Option<FrameRect>> {
        if size.contains(&0) {
            return Ok(None);
        }
        unsafe {
            // Check before the latency wait: a removed device may never signal it.
            self.video.device.d3d.GetDeviceRemovedReason()?;
            if size != self.size {
                // Output views are local to each blit, so no backbuffer survives ResizeBuffers.
                self.video.device.context.ClearState();
                self.chain
                    .ResizeBuffers(2, size[0], size[1], DXGI_FORMAT_UNKNOWN, self.flags)?;
                self.size = size;
                self.video.processor = None;
            }
            // Never queue decoded frames behind the compositor. The next decode replaces this one.
            if WaitForSingleObject(self.wait, 0) != WAIT_OBJECT_0 {
                return Ok(None);
            }
            let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            let rect = self.video.blit(frame, &back, size, fit)?;
            self.chain
                .Present(
                    0,
                    if self.tearing {
                        DXGI_PRESENT_ALLOW_TEARING
                    } else {
                        DXGI_PRESENT(0)
                    },
                )
                .ok()?;
            Ok(Some(rect))
        }
    }
}
/// Shared by swapchain rendering and headless offscreen GPU verification.
struct VideoProcessor {
    device: Device,
    input_size: [u32; 2],
    output_size: [u32; 2],
    processor: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    upload: Option<ID3D11Texture2D>,
}
impl VideoProcessor {
    fn new(device: Device) -> Self {
        Self {
            device,
            input_size: [0, 0],
            output_size: [0, 0],
            processor: None,
            upload: None,
        }
    }
    fn blit(
        &mut self,
        frame: &DecodedFrame,
        back: &ID3D11Texture2D,
        size: [u32; 2],
        fit: bool,
    ) -> Result<FrameRect> {
        unsafe {
            if self.output_size != size {
                self.output_size = size;
                self.processor = None;
            }
            let (w, h) = frame.size();
            let input = [w, h];
            let video: ID3D11VideoDevice = self.device.d3d.cast()?;
            let context: ID3D11VideoContext = self.device.context.cast()?;
            if self.input_size != input {
                self.input_size = input;
                self.upload = None;
                self.processor = None;
            }
            if self.processor.is_none() {
                let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    InputWidth: w,
                    InputHeight: h,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    OutputWidth: size[0],
                    OutputHeight: size[1],
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let enumerator = video.CreateVideoProcessorEnumerator(&desc)?;
                let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
                enumerator.GetVideoProcessorCaps(&mut caps)?;
                let mut best = None;
                for i in 0..caps.RateConversionCapsCount {
                    let mut c = D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS::default();
                    enumerator.GetVideoProcessorRateConversionCaps(i, &mut c)?;
                    let rank = (c.FutureFrames, c.PastFrames, i);
                    if best.is_none_or(|old| rank < old) {
                        best = Some(rank);
                    }
                }
                // Reference counts describe optimal deinterlacing/telecine, not a minimum
                // for this progressive, no-auto-processing conversion. Supply only now.
                let (_, _, index) = best.context("no video processor rate-conversion modes")?;
                let processor = video.CreateVideoProcessor(&enumerator, index)?;
                context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                context.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                self.processor = Some((enumerator, processor));
            }
            let (texture, slice) = if let Some(gpu) = frame.texture() {
                gpu
            } else {
                if self.upload.is_none() {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: w,
                        Height: h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        ..Default::default()
                    };
                    self.device
                        .d3d
                        .CreateTexture2D(&desc, None, Some(&mut self.upload))?;
                }
                let texture = self.upload.as_ref().context("NV12 upload texture")?;
                let bytes = frame.nv12()?;
                self.device.context.UpdateSubresource(
                    texture,
                    0,
                    None,
                    bytes.as_ptr().cast(),
                    w,
                    0,
                );
                (texture.clone(), 0)
            };
            let (enumerator, processor) = self.processor.as_ref().context("video processor")?;
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: slice,
                    },
                },
            };
            let mut input_view = None;
            video.CreateVideoProcessorInputView(
                &texture,
                enumerator,
                &desc,
                Some(&mut input_view),
            )?;
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view = None;
            video.CreateVideoProcessorOutputView(
                back,
                enumerator,
                &desc,
                Some(&mut output_view),
            )?;
            let target = RECT {
                left: 0,
                top: 0,
                right: size[0] as i32,
                bottom: size[1] as i32,
            };
            let mut source = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            let rect = FrameRect::layout(size, input, fit);
            let mut dest = RECT {
                left: rect.x as i32,
                top: rect.y as i32,
                right: (rect.x + rect.width) as i32,
                bottom: (rect.y + rect.height) as i32,
            };
            if !fit {
                // Clip 1:1 explicitly: video processor destination rectangles stay in bounds.
                source.left = (-dest.left).max(0);
                source.top = (-dest.top).max(0);
                source.right = w as i32 - (dest.right - size[0] as i32).max(0);
                source.bottom = h as i32 - (dest.bottom - size[1] as i32).max(0);
                dest.left = dest.left.max(0);
                dest.top = dest.top.max(0);
                dest.right = dest.right.min(size[0] as i32);
                dest.bottom = dest.bottom.min(size[1] as i32);
            }
            if source.left >= source.right
                || source.top >= source.bottom
                || dest.left >= dest.right
                || dest.top >= dest.bottom
            {
                return Ok(rect);
            }
            context.VideoProcessorSetOutputTargetRect(processor, true, Some(&target));
            context.VideoProcessorSetOutputBackgroundColor(
                processor,
                false,
                &D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.,
                            G: 0.,
                            B: 0.,
                            A: 1.,
                        },
                    },
                },
            );
            context.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&source));
            context.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dest));
            let (bt709, full) = frame.color_space();
            // D3D11 bitfields: YCbCr_Matrix bit 2; Nominal_Range bits 4..5 (1=16..235,2=0..255).
            context.VideoProcessorSetStreamColorSpace(
                processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (u32::from(bt709) << 2) | ((if full { 2 } else { 1 }) << 4),
                },
            );
            context.VideoProcessorSetOutputColorSpace(
                processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
            );
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input_view),
                ..Default::default()
            };
            let result = context.VideoProcessorBlt(
                processor,
                output_view.as_ref().context("output view")?,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            Ok(rect)
        }
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decode::{HevcDecoder, Mode},
        video::{Decoder, Parameters},
    };
    #[test]
    #[ignore = "DXGI swapchains require an interactive desktop; run via SillViewerInput with --ignored"]
    fn recreate_swapchain_on_the_same_window() -> Result<()> {
        use windows::{Win32::UI::WindowsAndMessaging::*, core::w};
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Sill render test"),
                WS_POPUP,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )?;
            let result = (|| -> Result<()> {
                Renderer::new(hwnd, Device::new()?)?.retire();
                Renderer::new(hwnd, Device::new()?)?.retire();
                Ok(())
            })();
            DestroyWindow(hwnd)?;
            result
        }
    }
    fn picture(mode: Mode) -> Result<(Device, HevcDecoder)> {
        let device = Device::new()?;
        let mut decoder = HevcDecoder::with_device(mode, Some(device.clone()))?;
        let bytes = include_bytes!("../../tests/data/testsrc2.hevc");
        let mut i = 0;
        let mut aud = 0;
        let mut end = bytes.len();
        while i + 4 < bytes.len() {
            let n = if bytes[i..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if bytes[i..].starts_with(&[0, 0, 1]) {
                3
            } else {
                i += 1;
                continue;
            };
            if (bytes[i + n] >> 1) & 63 == 35 {
                aud += 1;
                if aud == 2 {
                    end = i;
                    break;
                }
            }
            i += n;
        }
        let unit = sill_core::annexb::ParameterSets::default().convert(&bytes[..end])?;
        let p = Parameters::parse(&unit.parameters.context("clip parameters")?)?;
        decoder.configure(&p)?;
        let mut packet = p.annex_b();
        packet.extend(p.frame(&unit.frame)?);
        assert_eq!(decoder.decode(&packet, 0.)?, 1);
        Ok((device, decoder))
    }
    fn render(
        video: &mut VideoProcessor,
        frame: &DecodedFrame,
        size: [u32; 2],
        fit: bool,
    ) -> Result<Vec<u8>> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size[0],
                Height: size[1],
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut target = None;
            video
                .device
                .d3d
                .CreateTexture2D(&desc, None, Some(&mut target))?;
            let target = target.context("test output")?;
            video.blit(frame, &target, size, fit)?;
            let desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            };
            let mut stage = None;
            video
                .device
                .d3d
                .CreateTexture2D(&desc, None, Some(&mut stage))?;
            let stage = stage.context("test staging")?;
            video.device.context.CopyResource(&stage, &target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            video
                .device
                .context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut rgba = Vec::with_capacity(size[0] as usize * size[1] as usize * 4);
            for y in 0..size[1] as usize {
                let row = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                    size[0] as usize * 4,
                );
                for p in row.as_chunks::<4>().0 {
                    rgba.extend([p[2], p[1], p[0], p[3]]);
                }
            }
            video.device.context.Unmap(&stage, 0);
            Ok(rgba)
        }
    }
    fn exercise(mode: Mode) -> Result<()> {
        let (device, mut decoder) = picture(mode)?;
        let frame = decoder.latest_frame().context("decoded picture")?;
        let reference = decoder.rgba()?;
        let mut video = VideoProcessor::new(device);
        let rgba = render(&mut video, &frame, [1280, 720], true)?;
        let mut difference = 0u64;
        let mut samples = 0;
        for y in (10..710).step_by(37) {
            for x in (10..1270).step_by(43) {
                let i = (y * 1280 + x) * 4;
                for channel in 0..3 {
                    difference += rgba[i + channel].abs_diff(reference.bytes[i + channel]) as u64;
                    samples += 1;
                }
            }
        }
        let error = difference as f64 / samples as f64;
        assert!(error < 8., "video processor color difference {error:.2}");
        let fit = render(&mut video, &frame, [640, 640], true)?;
        assert_eq!(&fit[..3], &[0, 0, 0]);
        assert!(
            fit[(320 * 640 + 320) * 4..(320 * 640 + 320) * 4 + 3]
                .iter()
                .any(|v| *v > 10)
        );
        let crop = render(&mut video, &frame, [640, 360], false)?;
        let i = (180 * 640 + 320) * 4;
        let j = (360 * 1280 + 640) * 4;
        for channel in 0..3 {
            assert!(crop[i + channel].abs_diff(rgba[j + channel]) < 12);
        }
        Ok(())
    }
    #[test]
    fn software_nv12_video_processor_color_fit_and_crop() -> Result<()> {
        crate::runtime::use_cargo_profile_dir_for_tests();
        exercise(Mode::Sw)
    }
    #[test]
    fn hardware_nv12_video_processor_color_fit_and_crop() -> Result<()> {
        crate::runtime::use_cargo_profile_dir_for_tests();
        exercise(Mode::Hw)
    }
}
