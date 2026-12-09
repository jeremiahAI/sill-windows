use crate::{
    annexb::ParameterSets,
    capture::{self, Capture, Device, Frame},
    payloads::StreamSource,
    session::Host,
    video_policy::KeyframeRetry,
    wire::{Message, kind},
};
use anyhow::{Context, Result, ensure};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
        System::{Com::CoTaskMemFree, Variant::VARIANT},
    },
    core::{BOOL, GUID, Interface},
};

pub(crate) struct Converter {
    device: Device,
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}
impl Converter {
    pub(crate) fn new(
        device: &Device,
        input_w: u32,
        input_h: u32,
        width: u32,
        height: u32,
        fps: u32,
        format: DXGI_FORMAT,
    ) -> Result<Self> {
        unsafe {
            let video: ID3D11VideoDevice = device.d3d.cast()?;
            let context: ID3D11VideoContext = device.context.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: input_w,
                InputHeight: input_h,
                OutputFrameRate: rate,
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let src = RECT {
                left: 0,
                top: 0,
                right: input_w as i32,
                bottom: input_h as i32,
            };
            let dst = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
            context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 },
            );
            context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: if format == DXGI_FORMAT_NV12 {
                        (1 << 2) | (1 << 4)
                    } else {
                        0
                    },
                },
            );
            Ok(Self {
                device: device.clone(),
                video,
                context,
                enumerator,
                processor,
                width,
                height,
                format,
            })
        }
    }
    pub(crate) fn convert(&self, input: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            self.device
                .d3d
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.context("NV12 texture")?;
            let mut input_view = None;
            self.video.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                },
                Some(&mut input_view),
            )?;
            let mut output_view = None;
            self.video.CreateVideoProcessorOutputView(
                &texture,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                },
                Some(&mut output_view),
            )?;
            let output_view = output_view.context("video output view")?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                pInputSurface: ManuallyDrop::new(input_view),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            self.device.context.Flush();
            Ok(texture)
        }
    }
}
struct Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    _manager: IMFDXGIDeviceManager,
    converter: Converter,
    input_id: u32,
    output_id: u32,
    credits: usize,
    time: i64,
    stamps: crate::media_clock::VideoTimes,
    duration: i64,
    sets: ParameterSets,
    logged_bad_sample: bool,
    logged_missing_time: bool,
    recovery: KeyframeRetry,
    reduce_size: bool,
    bitrate: u32,
    bitrate_bounds: (u32, u32, u32),
}
unsafe fn media_type(format: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, format)?;
        ty.SetUINT64(&MF_MT_FRAME_SIZE, (width as u64) << 32 | height as u64)?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(ty)
    }
}
impl Encoder {
    fn new(
        device: &Device,
        frame: &Frame,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        speed: bool,
    ) -> Result<Self> {
        unsafe {
            let mut activations = std::ptr::null_mut();
            let mut count = 0;
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_HEVC,
            };
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&output),
                &mut activations,
                &mut count,
            )?;
            ensure!(
                count > 0,
                "No hardware HEVC Media Foundation encoder found; software fallback is not supported in stage 1"
            );
            let mut candidates = Vec::new();
            for entry in std::slice::from_raw_parts_mut(activations, count as usize) {
                if let Some(a) = entry.take() {
                    candidates.push(a);
                }
            }
            CoTaskMemFree(Some(activations.cast()));
            let mut errors = vec![];
            for activation in candidates {
                let result = (|| -> Result<Self> {
                    let transform: IMFTransform = activation.ActivateObject()?;
                    let attributes = transform.GetAttributes()?;
                    ensure!(
                        attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0,
                        "hardware MFT does not expose the async event model"
                    );
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    let mut token = 0;
                    let mut manager = None;
                    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                    let manager = manager.context("DXGI device manager")?;
                    manager.ResetDevice(&device.d3d, token)?;
                    transform
                        .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
                    let mut inputs = [0];
                    let mut outputs = [0];
                    let _ = transform.GetStreamIDs(&mut inputs, &mut outputs);
                    let codec: ICodecAPI = transform.cast()?;
                    let mut minimum = VARIANT::default();
                    let mut maximum = VARIANT::default();
                    let mut step = VARIANT::default();
                    let bitrate_bounds = if codec
                        .GetParameterRange(
                            &CODECAPI_AVEncCommonMeanBitRate,
                            &mut minimum,
                            &mut maximum,
                            &mut step,
                        )
                        .is_ok()
                    {
                        (
                            u32::try_from(&minimum).unwrap_or(64_000),
                            u32::try_from(&maximum).unwrap_or(u32::MAX),
                            u32::try_from(&step).unwrap_or(1),
                        )
                    } else {
                        (64_000, u32::MAX, 1)
                    };
                    let bitrate =
                        crate::video_policy::clamp_encoder_bitrate(bitrate, bitrate_bounds);
                    let output = media_type(&MFVideoFormat_HEVC, width, height, fps)?;
                    output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    output
                        .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)?;
                    transform.SetOutputType(outputs[0], &output, 0)?;
                    let input = media_type(&MFVideoFormat_NV12, width, height, fps)?;
                    transform.SetInputType(inputs[0], &input, 0)?;
                    codec
                        .SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true))
                        .context("low latency HEVC")?;
                    codec
                        .SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32))
                        .context("disable B frames")?;
                    codec.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                    )?;
                    codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate))?;
                    if let Err(e) =
                        codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(u32::MAX))
                    {
                        tracing::debug!("infinite GOP unavailable ({e}); using four seconds");
                        if let Err(e) =
                            codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 4))
                        {
                            tracing::warn!("GOP control unavailable; keeping encoder default: {e}");
                        }
                    }
                    if let Err(e) = codec.SetValue(
                        &CODECAPI_AVEncCommonQualityVsSpeed,
                        &VARIANT::from(if speed { 0u32 } else { 50u32 }),
                    ) {
                        tracing::debug!("quality/speed control unavailable: {e}");
                    }
                    let events: IMFMediaEventGenerator = transform.cast()?;
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    let converter = Converter::new(
                        device,
                        frame.width,
                        frame.height,
                        width,
                        height,
                        fps,
                        DXGI_FORMAT_NV12,
                    )?;
                    let mut encoder = Self {
                        transform,
                        events,
                        codec,
                        _manager: manager,
                        converter,
                        input_id: inputs[0],
                        output_id: outputs[0],
                        credits: 0,
                        time: 0,
                        stamps: Default::default(),
                        duration: 10_000_000 / fps as i64,
                        sets: ParameterSets::default(),
                        logged_bad_sample: false,
                        logged_missing_time: false,
                        recovery: KeyframeRetry::default(),
                        reduce_size: false,
                        bitrate,
                        bitrate_bounds,
                    };
                    encoder.sequence_header();
                    tracing::info!(width, height, fps, bitrate, "Hardware HEVC encoder started");
                    Ok(encoder)
                })();
                match result {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => {
                        errors.push(format!("{e:#}"));
                        let _ = activation.ShutdownObject();
                    }
                }
            }
            anyhow::bail!("No usable hardware HEVC encoder: {}", errors.join("; "))
        }
    }
    fn sequence_header(&mut self) {
        unsafe {
            if let Ok(ty) = self.transform.GetOutputCurrentType(self.output_id)
                && let Ok(n) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
                && n > 0
            {
                let mut bytes = vec![0; n as usize];
                if ty
                    .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)
                    .is_ok()
                    && let Err(e) = self.sets.convert(&bytes)
                {
                    self.log_sample(&bytes, &format!("sequence header: {e:#}"));
                }
            }
        }
    }
    fn log_sample(&mut self, bytes: &[u8], reason: &str) {
        if !self.logged_bad_sample {
            let prefix = bytes
                .iter()
                .take(16)
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            tracing::warn!(len = bytes.len(), first16 = %prefix, "skipping HEVC sample: {reason}");
            self.logged_bad_sample = true;
        }
    }
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        let bitrate = crate::video_policy::clamp_encoder_bitrate(bitrate, self.bitrate_bounds);
        if self.bitrate != bitrate {
            unsafe {
                self.codec
                    .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate))?;
            }
            self.bitrate = bitrate;
            tracing::debug!(bitrate, "HEVC bitrate adjusted for link capacity");
        }
        Ok(())
    }
    fn submit(&mut self, frame: &mut Frame, keyframe: bool) -> Result<bool> {
        if self.credits == 0 {
            return Ok(false);
        }
        unsafe {
            if keyframe {
                self.codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let nv12 = self.converter.convert(&frame.texture)?;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            let sample = MFCreateSample()?;
            let buffer2d: IMF2DBuffer = buffer.cast()?;
            buffer.SetCurrentLength(buffer2d.GetContiguousLength()?)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.duration)?;
            let now = crate::media_clock::monotonic()?;
            self.transform.ProcessInput(self.input_id, &sample, 0)?;
            self.stamps.submitted(
                self.time,
                crate::media_clock::frame_time(&mut frame.capture_time, now),
            );
            self.credits -= 1;
            self.time += self.duration;
        }
        Ok(true)
    }
    fn poll(&mut self) -> Result<Vec<Vec<Message>>> {
        let mut batches = vec![];
        unsafe {
            for _ in 0..32 {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => e,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e.into()),
                };
                event.GetStatus()?.ok()?;
                match event.GetType()? as i32 {
                    t if t == METransformNeedInput.0 => {
                        self.credits = (self.credits + 1).min(8);
                    }
                    t if t == METransformHaveOutput.0 => {
                        let info = self.transform.GetOutputStreamInfo(self.output_id)?;
                        let sample =
                            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                                let sample = MFCreateSample()?;
                                let buffer = MFCreateMemoryBuffer(info.cbSize.max(2 << 20))?;
                                sample.AddBuffer(&buffer)?;
                                Some(sample)
                            } else {
                                None
                            };
                        let mut output = MFT_OUTPUT_DATA_BUFFER {
                            dwStreamID: self.output_id,
                            pSample: ManuallyDrop::new(sample),
                            dwStatus: 0,
                            pEvents: ManuallyDrop::new(None),
                        };
                        let mut status = 0;
                        let result = self.transform.ProcessOutput(
                            0,
                            std::slice::from_mut(&mut output),
                            &mut status,
                        );
                        let sample = ManuallyDrop::take(&mut output.pSample);
                        ManuallyDrop::drop(&mut output.pEvents);
                        if let Err(e) = result {
                            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                                let ty =
                                    self.transform.GetOutputAvailableType(self.output_id, 0)?;
                                self.transform.SetOutputType(self.output_id, &ty, 0)?;
                                self.sequence_header();
                                continue;
                            }
                            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                                continue;
                            }
                            return Err(e.into());
                        }
                        if let Some(sample) = sample {
                            let capture_time = self.stamps.take(sample.GetSampleTime().ok());
                            let buffer = sample.ConvertToContiguousBuffer()?;
                            let mut data = std::ptr::null_mut();
                            let mut len = 0;
                            buffer.Lock(&mut data, None, Some(&mut len))?;
                            if len == 0 || data.is_null() {
                                buffer.Unlock()?;
                                continue;
                            }
                            let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
                            buffer.Unlock()?;
                            let au = match self.sets.convert(&bytes) {
                                Ok(au) => au,
                                Err(e) => {
                                    self.log_sample(&bytes, &format!("{e:#}"));
                                    self.reduce_size |= e.to_string().contains("2 MiB");
                                    self.recovery.failed();
                                    continue;
                                }
                            };
                            if !self.recovery.accept(au.keyframe) {
                                continue;
                            }
                            let timestamp = match capture_time {
                                Some(time) => crate::media_clock::wall_time(
                                    time,
                                    crate::media_clock::monotonic()?,
                                    crate::wire::now(),
                                ),
                                None => {
                                    if !self.logged_missing_time {
                                        tracing::warn!(
                                            "HEVC output lost its capture timestamp; A/V sync uses output time"
                                        );
                                        self.logged_missing_time = true;
                                    }
                                    crate::wire::now()
                                }
                            };
                            let mut batch = vec![];
                            if let Some(parameters) = au.parameters {
                                batch.push(Message {
                                    video: None,
                                    kind: kind::PARAMETER_SETS,
                                    timestamp,
                                    keyframe: true,
                                    payload: parameters,
                                });
                            }
                            if !au.frame.is_empty() {
                                batch.push(Message {
                                    video: None,
                                    kind: kind::FRAME,
                                    timestamp,
                                    keyframe: au.keyframe,
                                    payload: au.frame,
                                });
                            }
                            if !batch.is_empty() {
                                batches.push(batch);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(batches)
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}
fn dimensions(frame: &Frame, source: StreamSource, scale: f64, penalty: f64) -> (u32, u32) {
    let dpi = crate::sizer::source_dpi(source) as f64 / 96.;
    let ratio = (scale / dpi).min(1.) * penalty;
    let w = frame.width as f64 * ratio;
    let h = frame.height as f64 * ratio;
    let limit = (3840. / w.max(h))
        .min((3_686_400. / (w * h)).sqrt())
        .min(1.);
    (
        // Hardware HEVC encoders refuse very small frames.
        ((w * limit) as u32 & !1).max(160),
        ((h * limit) as u32 & !1).max(128),
    )
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Err(e) = run(&host) {
            tracing::error!("video worker stopped: {e:#}");
            host.request_shutdown();
        }
    })
}
fn run(host: &Arc<Host>) -> Result<()> {
    capture::initialize()?;
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }
    let mut device = Device::new()?;
    let mut previous = None;
    let mut capture: Option<Capture> = None;
    let mut encoder: Option<Encoder> = None;
    let mut last: Option<Frame> = None;
    let mut encode_size = (0, 0);
    let mut input_size = (0, 0);
    let mut last_submit = Instant::now() - Duration::from_secs(1);
    let mut retry = Instant::now();
    let mut penalty = 1.;
    let mut force = true;
    let mut pending = false;
    let mut gate_epoch = host.lock_snapshot().epoch;
    let mut picture = crate::lock_policy::Picture::Source;
    let mut secure_serial = 0;
    // After a lock/secure/unlock change the desktop may not be capturable for a moment;
    // retry quickly so the tablet never holds the previous picture for seconds.
    let mut fast_retry_until = Instant::now();
    while !host.shutdown.load(Ordering::Acquire) {
        host.poll_recovery();
        let desired = host.desired.lock().unwrap().clone();
        let gate = host.lock_snapshot();
        let protected = gate.reading.protected();
        if gate_epoch != gate.epoch {
            gate_epoch = gate.epoch;
            capture = None;
            encoder = None;
            last = None;
            pending = false;
            force = true;
            retry = Instant::now();
            secure_serial = 0;
            fast_retry_until = Instant::now() + crate::lock_policy::FAST_RETRY_WINDOW;
        }
        if !host.has_sessions() {
            capture = None;
            encoder = None;
            last = None;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if !protected && host.waiting_for_unlock_catalog() {
            capture = None;
            encoder = None;
            last = None;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if !protected
            && let Some(input) = host.input.get()
            && !input.ready(desired.generation)
        {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let source_changed = previous
            .as_ref()
            .is_none_or(|d: &crate::session::Desired| d.generation != desired.generation);
        let settings_changed = previous.as_ref().is_some_and(|d| {
            d.settings.capture_scale != desired.settings.capture_scale
                || d.settings.max_fps != desired.settings.max_fps
                || d.settings.prioritize_speed != desired.settings.prioritize_speed
                || d.viewport.fps != desired.viewport.fps
        });
        if source_changed {
            host.set_running(desired.generation, None);
            encoder = None;
            capture = None;
            last = None;
            pending = false;
            penalty = 1.;
            retry = Instant::now();
            force = true;
        }
        if settings_changed {
            encoder = None;
            force = true;
            pending = true;
        }
        previous = Some(desired.clone());
        if !protected {
            picture = crate::lock_policy::Picture::Source;
            if matches!(desired.source, StreamSource::None {}) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            if let StreamSource::Window { id } = desired.source
                && unsafe {
                    windows::Win32::UI::WindowsAndMessaging::IsIconic(crate::sizer::hwnd(id))
                        .as_bool()
                }
            {
                // Source placement runs on the input thread. Wait for restoration before WGC
                // sees an iconic window's zero size; do not start the normal 2-second backoff.
                retry = Instant::now();
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            if capture.is_none() && Instant::now() >= retry {
                match Capture::new(&device, desired.source) {
                    Ok(c) => capture = Some(c),
                    Err(e) => {
                        tracing::error!("capture start: {e:#}");
                        if desired.settings.virtual_display
                            && let Some(input) = host.input.get()
                        {
                            input.virtual_failed(
                                desired.generation,
                                format!("Window capture failed: {e}"),
                            );
                        }
                        let restoring = matches!(desired.source, StreamSource::Window { id }
                        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(crate::sizer::hwnd(id)).as_bool() });
                        retry = Instant::now()
                            + if restoring {
                                Duration::from_millis(25)
                            } else {
                                crate::lock_policy::capture_retry(
                                    Instant::now(),
                                    fast_retry_until,
                                    Duration::from_secs(2),
                                )
                            };
                    }
                }
            }
            if let Some(c) = &mut capture {
                match c.next(&device) {
                    Ok(Some(frame)) => {
                        let size = (frame.width, frame.height);
                        if input_size != size {
                            encoder = None;
                            input_size = size;
                            force = true;
                        }
                        last = Some(frame);
                        pending = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!("capture: {e:#}");
                        if desired.settings.virtual_display
                            && let Some(input) = host.input.get()
                        {
                            input.virtual_failed(
                                desired.generation,
                                format!("Window capture failed: {e}"),
                            );
                        }
                        encoder = None;
                        capture = None;
                        retry = Instant::now()
                            + crate::lock_policy::capture_retry(
                                Instant::now(),
                                fast_retry_until,
                                Duration::from_secs(1),
                            );
                    }
                }
            }
        } else {
            capture = None;
            let dimensions = crate::displays::list()
                .into_iter()
                .find(|d| d.primary)
                .map(|d| {
                    let ratio = (desired.settings.capture_scale / (d.dpi as f64 / 96.)).min(1.);
                    crate::secure_protocol::fit_size(
                        ((d.rect.right - d.rect.left) as f64 * ratio) as u32,
                        ((d.rect.bottom - d.rect.top) as f64 * ratio) as u32,
                        1920,
                        1200,
                    )
                })
                .unwrap_or((1280, 800));
            host.secure.size(dimensions.0, dimensions.1);
            let pixels = host.secure.pixels(gate);
            let next_picture = if pixels.is_some() {
                crate::lock_policy::Picture::Secure
            } else {
                crate::lock_policy::Picture::Placeholder
            };
            if picture != next_picture {
                picture = next_picture;
                last = None;
                encoder = None;
                pending = false;
                force = true;
                retry = Instant::now();
            }
            if Instant::now() < retry {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            let upload = if let Some((serial, pixels)) = pixels {
                if serial != secure_serial || last.is_none() {
                    Some(
                        device
                            .upload_bgra(pixels.width, pixels.height, &pixels.bgra)
                            .map(|f| (f, serial)),
                    )
                } else {
                    None
                }
            } else if last.is_none() {
                Some(
                    device
                        .upload_bgra(
                            dimensions.0,
                            dimensions.1,
                            &vec![0; dimensions.0 as usize * dimensions.1 as usize * 4],
                        )
                        .map(|f| (f, 0)),
                )
            } else {
                None
            };
            if let Some(upload) = upload {
                match upload {
                    Ok((frame, serial)) => {
                        if picture == crate::lock_policy::Picture::Placeholder {
                            tracing::info!("cap.placeholder: black still; no desktop capture");
                        }
                        last = Some(frame);
                        secure_serial = serial;
                        pending = true;
                    }
                    Err(e) => {
                        tracing::warn!("secure frame upload will retry: {e:#}");
                        encoder = None;
                        capture = None;
                        last = None;
                        pending = false;
                        force = true;
                        if unsafe { device.d3d.GetDeviceRemovedReason() }.is_err() {
                            match Device::new() {
                                Ok(next) => device = next,
                                Err(e) => tracing::warn!("D3D device recreation will retry: {e:#}"),
                            }
                        }
                        retry = Instant::now() + Duration::from_millis(500);
                        continue;
                    }
                }
            }
            if let Some(frame) = &last
                && input_size != (frame.width, frame.height)
            {
                input_size = (frame.width, frame.height);
                encoder = None;
                force = true;
            }
        }
        let fps = desired
            .viewport
            .fps
            .unwrap_or(60)
            .clamp(24, 120)
            .min(desired.settings.max_fps)
            .min(if protected { 30 } else { 120 });
        force |= host.keyframe.swap(false, Ordering::AcqRel);
        if let Some(frame) = &mut last {
            let size = if protected {
                (
                    (frame.width as f64 * penalty) as u32 & !1,
                    (frame.height as f64 * penalty) as u32 & !1,
                )
            } else {
                dimensions(
                    frame,
                    desired.source,
                    desired.settings.capture_scale,
                    penalty,
                )
            };
            let size = (size.0.max(160), size.1.max(128));
            if size != encode_size {
                encoder = None;
                encode_size = size;
                force = true;
            }
            if encoder.is_none() && Instant::now() >= retry {
                match Encoder::new(
                    &device,
                    frame,
                    size.0,
                    size.1,
                    fps,
                    crate::video_policy::encoder_bitrate(host.encode_bitrate(), fps),
                    desired.settings.prioritize_speed,
                ) {
                    Ok(e) => {
                        encoder = Some(e);
                        pending = true;
                        force = true;
                    }
                    Err(e) => {
                        tracing::error!(
                            input_w = frame.width,
                            input_h = frame.height,
                            out_w = size.0,
                            out_h = size.1,
                            "HEVC start: {e:#}"
                        );
                        retry = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
            if let Some(e) = &mut encoder {
                let mut restart = false;
                let result = (|| -> Result<()> {
                    for mut batch in e.poll()? {
                        for message in &mut batch {
                            message.video = Some(crate::lock_policy::VideoTag {
                                picture,
                                epoch: gate.epoch,
                            });
                        }
                        host.set_running(
                            desired.generation,
                            Some(crate::payloads::RunningStream {
                                width: size.0,
                                height: size.1,
                                fps,
                                mbps: crate::video_policy::encoder_bitrate(
                                    host.encode_bitrate(),
                                    fps,
                                ) / 1_000_000,
                                on_virtual_display: false,
                            }),
                        );
                        host.video_for_source(batch, desired.generation);
                    }
                    if std::mem::take(&mut e.reduce_size) {
                        penalty = (penalty * 0.75).max(0.25);
                        // At the size floor, recreate rather than reusing an MFT that keeps
                        // emitting oversized forced frames. The retry also re-encodes static input.
                        restart = dimensions(
                            frame,
                            desired.source,
                            desired.settings.capture_scale,
                            penalty,
                        ) == size;
                    }
                    force |= e.recovery.request(Instant::now());
                    e.set_bitrate(crate::video_policy::encoder_bitrate(
                        host.encode_bitrate(),
                        fps,
                    ))?;
                    if !restart
                        && !host.video_backed_up()
                        && (pending || force)
                        && last_submit.elapsed() >= Duration::from_secs_f64(1. / fps as f64)
                        && e.submit(frame, force)?
                    {
                        last_submit = Instant::now();
                        pending = false;
                        force = false;
                    }
                    Ok(())
                })();
                if restart {
                    tracing::warn!("oversized HEVC sample at size floor; recreating encoder");
                    encoder = None;
                    force = true;
                    retry = Instant::now() + Duration::from_millis(500);
                } else if let Err(error) = result {
                    tracing::error!("HEVC: {error:#}");
                    if error.to_string().contains("2 MiB") {
                        penalty = (penalty * 0.75).max(0.25);
                    }
                    encoder = None;
                    force = true;
                    retry = Instant::now() + Duration::from_millis(500);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(encoder);
    drop(capture);
    unsafe {
        MFShutdown()?;
    }
    Ok(())
}
