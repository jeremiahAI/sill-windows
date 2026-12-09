//! WASAPI capture and FDK encoding on one COM MTA thread. No capture/codec work on tokio.
use crate::{
    audio::{self, CaptureTimes, Packetizer, PcmSample, Resampler},
    audio_encoder::{BITRATE, EldEncoder, RATE},
    payloads::StreamSource,
    session::Host,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    mem::{ManuallyDrop, size_of},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, PROPERTYKEY, WAIT_FAILED},
        Media::{
            Audio::*,
            KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
        },
        System::{
            Com::{StructuredStorage::*, *},
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
    },
    core::{HRESULT, IUnknown, Interface, Owned, PCWSTR, Ref, implement},
};

#[derive(Clone, Debug, PartialEq)]
enum Key {
    System,
    Process(u32),
}
impl Key {
    fn label(&self) -> String {
        match self {
            Self::System => "system".into(),
            Self::Process(pid) => pid.to_string(),
        }
    }
}
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Completion(Arc<(Mutex<bool>, Condvar)>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let (lock, ready) = &*self.0;
        *lock.lock().unwrap() = true;
        ready.notify_one();
        Ok(())
    }
}
fn process_client(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // This PROPVARIANT borrows `params`; it is never cleared.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: std::ptr::from_mut(&mut params).cast(),
                    },
                },
            }),
        },
    });
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = Completion(done.clone()).into();
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(std::ptr::from_ref(&*variant)),
            &handler,
        )?;
        // Activation reads `params` until it completes, so wait for completion before
        // `params` leaves scope. It completes promptly (well under a millisecond on the test PC).
        let (lock, ready) = &*done;
        let mut completed = lock.lock().unwrap();
        while !*completed {
            completed = ready.wait(completed).unwrap();
        }
        drop(completed);
        let mut status = HRESULT(0);
        let mut activated: Option<IUnknown> = None;
        operation.GetActivateResult(&mut status, &mut activated)?;
        status.ok()?;
        Ok(activated
            .context("process loopback returned no interface")?
            .cast()?)
    }
}
fn default_device(enumerator: &IMMDeviceEnumerator) -> Result<(IMMDevice, String)> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = device.GetId()?;
        let name = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        Ok((device, name?))
    }
}

#[derive(Default)]
struct DeviceChanges {
    dirty: AtomicBool,
    device: Mutex<Option<String>>,
}
impl DeviceChanges {
    fn changed(&self, id: &PCWSTR) {
        let device = self.device.lock().unwrap();
        if device.is_none()
            || (!id.is_null() && unsafe { id.to_string() }.ok().as_ref() == device.as_ref())
        {
            self.dirty.store(true, Ordering::Release);
        }
    }
}
#[implement(IMMNotificationClient)]
struct DeviceNotifications(Arc<DeviceChanges>);
impl IMMNotificationClient_Impl for DeviceNotifications_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.0.changed(id);
        Ok(())
    }
    fn OnDeviceAdded(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.0.changed(id);
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.0.changed(id);
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.0.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        if *key == PKEY_AudioEngine_DeviceFormat || *key == PKEY_AudioEngine_OEMFormat {
            self.0.changed(id);
        }
        Ok(())
    }
}
struct EndpointNotifications {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}
impl EndpointNotifications {
    fn new(enumerator: &IMMDeviceEnumerator, changes: Arc<DeviceChanges>) -> Result<Self> {
        let client: IMMNotificationClient = DeviceNotifications(changes).into();
        unsafe {
            enumerator.RegisterEndpointNotificationCallback(&client)?;
        }
        Ok(Self {
            enumerator: enumerator.clone(),
            client,
        })
    }
}
impl Drop for EndpointNotifications {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}
fn device_invalidated(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|e| {
            e.code() == AUDCLNT_E_DEVICE_INVALIDATED || e.code() == AUDCLNT_E_RESOURCES_INVALIDATED
        })
}
struct Capture {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    sample: PcmSample,
    rate: u32,
    channels: usize,
    align: usize,
    actual: Key,
    // Dropped after the stopped client and its capture service release their references.
    event: Owned<HANDLE>,
    times: CaptureTimes,
    device_id: Option<String>,
}
impl Capture {
    fn new(enumerator: &IMMDeviceEnumerator, key: &Key) -> Result<Self> {
        let device = default_device(enumerator);
        if let Key::Process(pid) = key {
            match process_client(*pid)
                .and_then(|client| Self::initialize(client, true, key.clone()))
            {
                Ok(mut c) => {
                    c.device_id = device.ok().map(|(_, id)| id);
                    return Ok(c);
                }
                Err(error) => tracing::info!(pid, "audio capture fallback to system: {error:#}"),
            }
        }
        let (device, id) = device?;
        let mut capture =
            unsafe { Self::initialize(device.Activate(CLSCTX_ALL, None)?, false, Key::System)? };
        capture.device_id = Some(id);
        Ok(capture)
    }
    fn initialize(client: IAudioClient, process: bool, actual: Key) -> Result<Self> {
        unsafe {
            let event = Owned::new(CreateEventW(None, false, false, None)?);
            // Locals drop in reverse declaration order, before parameters. Move the
            // client here so even a GetService/Start error releases it before event.
            let client = client;
            // The virtual process endpoint does not implement GetMixFormat. Its virtual mixer
            // accepts an explicit format; default-device loopback uses the endpoint's real mix.
            let fixed = WAVEFORMATEX {
                wFormatTag: 3,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let allocated = if process {
                None
            } else {
                Some(client.GetMixFormat()?)
            };
            let ptr = allocated.unwrap_or(&fixed as *const _ as *mut _);
            let initialized = (|| -> Result<_> {
                ensure!(!ptr.is_null(), "null WASAPI mix format");
                let wave = ptr.read_unaligned();
                let tag = wave.wFormatTag;
                let bits = wave.wBitsPerSample;
                let mut float = tag == 3;
                if tag as u32 == WAVE_FORMAT_EXTENSIBLE {
                    ensure!(wave.cbSize >= 22, "short extensible mix format");
                    let ext = (ptr as *const WAVEFORMATEXTENSIBLE).read_unaligned();
                    let subtype = ext.SubFormat;
                    float = subtype
                        == windows::core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
                    ensure!(
                        float || subtype == KSDATAFORMAT_SUBTYPE_PCM,
                        "unsupported mix subtype"
                    );
                } else {
                    ensure!(tag == 1 || float, "unsupported mix format {tag}");
                }
                let sample = match (float, bits) {
                    (true, 32) => PcmSample::Float32,
                    (false, 16) => PcmSample::S16,
                    (false, 24) => PcmSample::S24,
                    (false, 32) => PcmSample::S32,
                    _ => bail!("unsupported mix sample width {bits}"),
                };
                let channels = wave.nChannels as usize;
                let align = wave.nBlockAlign as usize;
                let rate = wave.nSamplesPerSec;
                ensure!(
                    channels > 0
                        && channels <= 32
                        && align >= channels * sample.bytes()
                        && (8000..=384000).contains(&rate),
                    "invalid mix format"
                );
                let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | if process {
                        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    } else {
                        0
                    };
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, ptr, None)?;
                client.SetEventHandle(*event)?;
                let capture = client.GetService::<IAudioCaptureClient>()?;
                client.Start()?;
                Ok((capture, sample, rate, channels, align))
            })();
            if let Some(ptr) = allocated {
                CoTaskMemFree(Some(ptr.cast()));
            }
            let (capture, sample, rate, channels, align) = initialized?;
            Ok(Self {
                capture,
                client,
                sample,
                rate,
                channels,
                align,
                actual,
                event,
                times: CaptureTimes::default(),
                device_id: None,
            })
        }
    }
    fn wait(&self) -> Result<()> {
        let status = unsafe { WaitForSingleObject(*self.event, 20) };
        if status == WAIT_FAILED {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(())
    }
    fn next(&mut self) -> Result<Option<(Vec<f32>, f64, bool)>> {
        unsafe {
            if self.capture.GetNextPacketSize()? == 0 {
                return Ok(None);
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            let mut qpc = 0;
            self.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            // AUDCLNT_S_BUFFER_EMPTY is a successful HRESULT, with no buffer to release.
            if frames == 0 {
                return Ok(None);
            }
            // Release the WASAPI buffer even when conversion rejects its layout.
            let converted = (|| {
                ensure!(frames <= self.rate * 2, "oversized WASAPI buffer");
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    Ok(vec![0.; frames as usize * 2])
                } else {
                    ensure!(!data.is_null(), "null WASAPI sample buffer");
                    audio::stereo(
                        std::slice::from_raw_parts(data, frames as usize * self.align),
                        self.sample,
                        self.channels,
                        self.align,
                    )
                }
            })();
            let release = self.capture.ReleaseBuffer(frames);
            let samples = converted?;
            release?;
            let now = crate::media_clock::monotonic()?;
            let discontinuity = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
            let stamp = (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0)
                .then_some(qpc as f64 / 10_000_000.);
            let time = self
                .times
                .next(frames, self.rate, stamp, now, discontinuity);
            Ok(Some((samples, time, discontinuity)))
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
struct Pipeline {
    capture: Capture,
    resampler: Resampler,
    encoder: Option<EldEncoder>,
    packetizer: Option<Packetizer>,
    format: Option<crate::wire::Message>,
    epoch: u16,
    seq: u32,
}
impl Pipeline {
    fn new(enumerator: &IMMDeviceEnumerator, key: &Key) -> Result<Self> {
        let capture = Capture::new(enumerator, key)?;
        Ok(Self {
            resampler: Resampler::new(capture.rate)?,
            capture,
            encoder: None,
            packetizer: None,
            format: None,
            epoch: 0,
            seq: 0,
        })
    }
    fn take(
        &mut self,
        host: &Host,
        generation: u64,
        revision: usize,
        app: Option<&str>,
        next_epoch: &mut u16,
    ) -> Result<()> {
        // Bound each poll so continuous capture cannot prevent source/off/shutdown checks.
        for _ in 0..16 {
            let Some((samples, time, discontinuity)) = self.capture.next()? else {
                break;
            };
            if discontinuity {
                self.resampler.reset();
                if let Some(p) = &mut self.packetizer {
                    p.reset();
                }
            }
            let (samples, time, reset) = self.resampler.push(&samples, time);
            if reset && let Some(p) = &mut self.packetizer {
                p.reset();
            }
            if samples.is_empty() {
                continue;
            }
            let app = if self.capture.actual == Key::System {
                None
            } else {
                app
            };
            if self.encoder.is_none() {
                let encoder = EldEncoder::new(Packetizer::packet_size(samples.len() / 2))?;
                *next_epoch = next_epoch.wrapping_add(1);
                self.epoch = *next_epoch;
                self.format = Some(audio::format(&encoder, self.epoch, app)?);
                self.packetizer = Some(Packetizer::new(encoder.frames, encoder.priming));
                tracing::info!(source=if app.is_some(){"app"}else{"desktop"}, process=%self.capture.actual.label(), rate=RATE, channels=2, bitrate=BITRATE, frames=encoder.frames, "audio started");
                self.encoder = Some(encoder);
            }
            if !host.activate_audio(generation, revision, self.epoch) {
                return Ok(());
            }
            let encoder = self.encoder.as_mut().unwrap();
            for block in self.packetizer.as_mut().unwrap().push(&samples, time) {
                if block.segment {
                    encoder.reset()?;
                }
                let bytes = encoder.encode(&block.samples)?;
                let stamp = crate::media_clock::wall_time(
                    block.time,
                    crate::media_clock::monotonic()?,
                    crate::wire::now(),
                );
                let packet = audio::packet(self.epoch, self.seq, block.segment, stamp, &bytes)?;
                self.seq = self.seq.wrapping_add(1);
                host.audio_packets(self.epoch, self.format.as_ref().unwrap(), packet);
            }
        }
        Ok(())
    }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("sill.audio".into())
        .spawn(move || {
            unsafe {
                if let Err(error) = CoInitializeEx(None, COINIT_MULTITHREADED).ok() {
                    host.set_audio_note(Some(format!("Audio initialization failed: {error}")));
                    return;
                }
            }
            if let Err(error) = run(&host) {
                tracing::warn!("audio worker: {error:#}");
                host.set_audio_note(Some(format!("Audio unavailable: {error}")));
            }
            host.clear_audio();
            unsafe {
                CoUninitialize();
            }
        })
        .expect("audio thread")
}
fn run(host: &Host) -> Result<()> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let changes = Arc::new(DeviceChanges::default());
    let _notifications = match EndpointNotifications::new(&enumerator, changes.clone()) {
        Ok(notifications) => Some(notifications),
        Err(error) => {
            tracing::warn!(
                "audio endpoint notifications unavailable; polling every 1 s: {error:#}"
            );
            None
        }
    };
    let mut current: Option<Key> = None;
    let mut pipeline: Option<Pipeline> = None;
    let mut device_id: Option<String> = None;
    let mut device_poll = Instant::now() - Duration::from_secs(1);
    let mut retry = Instant::now();
    let mut epoch = 0u16;
    let mut revision = host.audio_revision.load(Ordering::Acquire);
    let mut generation = host.desired.lock().unwrap().generation;
    let mut source_pid = None;
    while !host.shutdown.load(Ordering::Acquire) {
        let desired = host.desired.lock().unwrap().clone();
        let (wanted, app) = if host.audio_wanted() {
            match desired.source {
                StreamSource::Window { id } => {
                    if !source_pid.is_some_and(|(window, gen_id, _)| {
                        window == id && gen_id == desired.generation
                    }) {
                        let pid = crate::catalog::content_pid(crate::sizer::hwnd(id));
                        source_pid = (pid != 0).then_some((id, desired.generation, pid));
                    }
                    let pid = source_pid.map_or(0, |(_, _, pid)| pid);
                    if pid == 0 || pid == std::process::id() {
                        host.set_audio_note(Some(
                            if pid == 0 {
                                "The streamed window’s process is unavailable."
                            } else {
                                "Sill’s own sound is not shared."
                            }
                            .into(),
                        ));
                        (None, None)
                    } else {
                        let app = host
                            .catalog
                            .borrow()
                            .iter()
                            .find(|w| w.id == id)
                            .map(|w| w.app_name.clone())
                            .unwrap_or_else(|| format!("pid {pid}"));
                        (Some(Key::Process(pid)), Some(app))
                    }
                }
                StreamSource::Desktop {} => (Some(Key::System), None),
                StreamSource::None {} => (None, None),
            }
        } else {
            (None, None)
        };
        let notified = changes.dirty.swap(false, Ordering::AcqRel);
        let changed_device =
            if wanted.is_some() && (notified || device_poll.elapsed() >= Duration::from_secs(1)) {
                device_poll = Instant::now();
                let next = default_device(&enumerator).ok().map(|(_, id)| id);
                let changed = current.is_some() && (next != device_id || notified);
                if changed {
                    tracing::info!("audio default device changed");
                }
                device_id = next;
                *changes.device.lock().unwrap() = device_id.clone();
                changed
            } else {
                false
            };
        let next_revision = host.audio_revision.load(Ordering::Acquire);
        if current != wanted
            || changed_device
            || revision != next_revision
            || generation != desired.generation
        {
            revision = next_revision;
            generation = desired.generation;
            if let Some(p) = pipeline.take() {
                tracing::info!(source=if p.capture.actual == Key::System {"desktop"} else {"app"}, process=%p.capture.actual.label(), rate=RATE, channels=2, bitrate=BITRATE,"audio stopped (source, setting or device changed)");
            }
            host.clear_audio();
            if wanted.is_some() || !host.audio_requested() {
                host.set_audio_note(None);
            }
            current = wanted.clone();
            retry = Instant::now();
        }
        if let Some(key) = &wanted {
            if pipeline.is_none() && host.audio_wanted() && Instant::now() >= retry {
                let made = Pipeline::new(&enumerator, key);
                match made {
                    Ok(p) => {
                        tracing::info!(wanted=%key.label(), actual=%p.capture.actual.label(), "audio capture opened");
                        let fallback = *key != p.capture.actual;
                        host.set_audio_note(fallback.then(|| {
                            "Per-window audio is unavailable; sharing system audio.".into()
                        }));
                        device_id = p.capture.device_id.clone();
                        *changes.device.lock().unwrap() = device_id.clone();
                        device_poll = Instant::now();
                        pipeline = Some(p);
                    }
                    Err(error) => {
                        tracing::warn!(process=%key.label(),"audio capture: {error:#}");
                        host.set_audio_note(Some(format!("Audio capture unavailable: {error}")));
                        retry = Instant::now()
                            + if device_invalidated(&error) {
                                Duration::from_millis(200)
                            } else {
                                Duration::from_secs(10)
                            };
                    }
                }
            }
            if let Some(p) = &mut pipeline
                && let Err(error) = p.capture.wait().and_then(|()| {
                    p.take(
                        host,
                        desired.generation,
                        revision,
                        app.as_deref(),
                        &mut epoch,
                    )
                })
            {
                tracing::info!(source=if p.capture.actual == Key::System {"desktop"} else {"app"}, process=%p.capture.actual.label(),rate=RATE,channels=2,bitrate=BITRATE,"audio stopped (capture/encoder error): {error:#}");
                let process_failed = matches!(p.capture.actual, Key::Process(_));
                pipeline = None;
                host.clear_audio();
                let invalidated = device_invalidated(&error);
                if invalidated {
                    // Reopen normal endpoint/format churn before showing a failure note.
                    retry = Instant::now() + Duration::from_millis(200);
                } else {
                    host.set_audio_note(Some(format!("Audio interrupted: {error}")));
                    retry = Instant::now() + Duration::from_secs(10);
                }
                if process_failed && !invalidated {
                    tracing::info!(process=%key.label(), "audio capture fallback to system after interruption");
                    if let Ok(next) = Pipeline::new(&enumerator, &Key::System) {
                        device_id = next.capture.device_id.clone();
                        *changes.device.lock().unwrap() = device_id.clone();
                        device_poll = Instant::now();
                        pipeline = Some(next);
                        host.set_audio_note(Some(
                            "Per-window audio is unavailable; sharing system audio.".into(),
                        ));
                    }
                }
            }
        }
        if pipeline.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if let Some(p) = pipeline {
        tracing::info!(source=if p.capture.actual == Key::System {"desktop"} else {"app"}, process=%p.capture.actual.label(),rate=RATE,channels=2,bitrate=BITRATE,"audio stopped (shutdown)");
    }
    Ok(())
}

/// Diagnostic: open process loopback for `pid` outside the host and read for three seconds.
pub fn probe(pid: u32) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let client = process_client(pid)?;
    eprintln!("probe: activated");
    let mut capture = Capture::initialize(client, true, Key::Process(pid))?;
    eprintln!("probe: initialized");
    let started = Instant::now();
    let (mut packets, mut frames) = (0usize, 0usize);
    while started.elapsed() < Duration::from_secs(3) {
        capture.wait()?;
        while let Some((samples, _, _)) = capture.next()? {
            packets += 1;
            frames += samples.len() / 2;
        }
    }
    eprintln!("probe: {packets} packets, {frames} frames");
    Ok(())
}
