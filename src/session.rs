use crate::lock_policy::WindowListGate;
use crate::{
    identity::{self, Identity},
    lock_policy::{self, Decision, Picture, Reading, Request as LockRequest, Snapshot},
    pairing::{self, PairingWindow},
    payloads::*,
    tls,
    video_policy::BitrateControl,
    wire::{self, Message, kind},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Notify, broadcast, watch},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Desired {
    pub source: StreamSource,
    pub viewport: Viewport,
    pub viewport_received: bool,
    pub settings: Settings,
    pub generation: u64,
}
#[derive(Default)]
struct VideoQueue {
    batches: VecDeque<Vec<Message>>,
    waiting: bool,
    last_request: Option<Instant>,
    recovery_pending: bool,
}
impl VideoQueue {
    fn request_recovery(&mut self, now: Instant) -> bool {
        if self.recovery_pending
            && self
                .last_request
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.recovery_pending = false;
            self.last_request = Some(now);
            true
        } else {
            false
        }
    }
}
#[derive(Default)]
struct VideoSink {
    queue: Mutex<VideoQueue>,
    notify: Notify,
}
impl VideoSink {
    /// Returns true only when this frame caused a new recovery request.
    #[cfg(test)]
    fn push(&self, batch: Vec<Message>) -> bool {
        self.push_at(batch, Instant::now())
    }
    fn push_at(&self, batch: Vec<Message>, now: Instant) -> bool {
        let key = batch.iter().any(|m| m.kind == kind::FRAME && m.keyframe);
        let mut q = self.queue.lock().unwrap();
        if q.waiting && !key {
            return q.request_recovery(now);
        }
        if q.batches.len() >= 16 {
            // Keep complete parameter-set/keyframe batches; discard dependent frames together.
            q.batches
                .retain(|b| b.iter().any(|m| m.kind == kind::FRAME && m.keyframe));
            if !key {
                q.waiting = true;
                q.recovery_pending = true;
                return q.request_recovery(now);
            }
        }
        if key {
            q.waiting = false;
            q.recovery_pending = false;
        }
        q.batches.push_back(batch);
        drop(q);
        self.notify.notify_one();
        false
    }
    fn pop(&self) -> Option<Vec<Message>> {
        self.queue.lock().unwrap().batches.pop_front()
    }
}
pub struct Host {
    pub identity: Mutex<Identity>,
    pub name: String,
    pub pairing: Mutex<Option<PairingWindow>>,
    pub desired: Mutex<Desired>,
    pub keyframe: AtomicBool,
    pub shutdown: AtomicBool,
    pub catalog: watch::Sender<Vec<WindowInfo>>,
    pub media: Mutex<HashMap<String, Message>>,
    sinks: Mutex<HashMap<usize, Arc<VideoSink>>>,
    next_session: AtomicUsize,
    pub events: broadcast::Sender<Message>,
    pub state: Mutex<HashMap<String, Message>>,
    pub connected: Mutex<HashMap<usize, String>>,
    pub input_counts: Mutex<HashMap<usize, u64>>,
    controls: Mutex<HashMap<usize, (String, tokio::sync::mpsc::Sender<Message>)>>,
    #[cfg(windows)]
    pub input: std::sync::OnceLock<crate::input::InputThread>,
    #[cfg(windows)]
    pub features: std::sync::OnceLock<std::sync::mpsc::SyncSender<crate::features::Request>>,
    #[cfg(windows)]
    pub clipboard:
        std::sync::OnceLock<std::sync::mpsc::SyncSender<crate::clipboard_windows::Request>>,
    bitrate: Mutex<BitrateControl>,
    stats: Mutex<HashMap<usize, BitrateControl>>,
    closing: watch::Sender<u64>,
    pub icons: Mutex<HashMap<String, Message>>,
    settings_write: Mutex<()>,
    pub audio_sinks: Mutex<HashMap<usize, Arc<crate::audio::Sink>>>,
    pub audio_epoch: Mutex<Option<u16>>,
    pub audio_revision: AtomicUsize,
    audio_note: Mutex<Option<String>>,
    video_generation: AtomicU64,
    virtual_status: Mutex<(bool, bool, Option<String>)>,
    running: Mutex<Option<RunningStream>>,
    gate: Mutex<Snapshot>,
    restore: Mutex<lock_policy::Restore>,
    unlock_pending: Mutex<Option<(u64, bool)>>,
    refused: Mutex<HashMap<u8, Instant>>,
    lock_established: AtomicBool,
    catalog_revision: AtomicU64,
    #[cfg(windows)]
    pub secure: crate::secure::Bridge,
}
impl Host {
    pub fn new(id: Identity, name: String) -> Arc<Self> {
        let settings = std::fs::read(id.directory.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
            .filter(Settings::valid)
            .unwrap_or_default();
        Arc::new(Self {
            identity: Mutex::new(id),
            name,
            pairing: Mutex::new(None),
            desired: Mutex::new(Desired {
                source: StreamSource::None {},
                viewport: Viewport::default(),
                viewport_received: false,
                settings,
                generation: 0,
            }),
            keyframe: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
            catalog: watch::channel(vec![]).0,
            media: Mutex::new(HashMap::new()),
            sinks: Mutex::new(HashMap::new()),
            next_session: AtomicUsize::new(1),
            bitrate: Mutex::new(BitrateControl::default()),
            stats: Mutex::new(HashMap::new()),
            closing: watch::channel(0).0,
            icons: Mutex::new(HashMap::new()),
            settings_write: Mutex::new(()),
            audio_sinks: Mutex::new(HashMap::new()),
            audio_epoch: Mutex::new(None),
            audio_revision: AtomicUsize::new(0),
            audio_note: Mutex::new(None),
            video_generation: AtomicU64::new(0),
            virtual_status: Mutex::new((false, false, Some("Virtual Display requires the Sill Windows service and driver. Run sill-windows install as Administrator.".into()))),
            running: Mutex::new(None),
            gate: Mutex::new(Snapshot { reading: if cfg!(windows) { Reading::OffConsole } else { Reading::Unlocked }, epoch: 0 }),
            restore: Mutex::new(lock_policy::Restore::default()),
            unlock_pending: Mutex::new(None),
            refused: Mutex::new(HashMap::new()),
            lock_established: AtomicBool::new(false),
            catalog_revision: AtomicU64::new(0),
            #[cfg(windows)]
            secure: crate::secure::Bridge::default(),

            events: broadcast::channel(64).0,
            state: Mutex::new(HashMap::new()),
            connected: Mutex::new(HashMap::new()),
            input_counts: Mutex::new(HashMap::new()),
            controls: Mutex::new(HashMap::new()),
            #[cfg(windows)]
            input: std::sync::OnceLock::new(),
            #[cfg(windows)]
            features: std::sync::OnceLock::new(),
            #[cfg(windows)]
            clipboard: std::sync::OnceLock::new(),
        })
    }
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.closing.send_modify(|n| *n += 1);
    }
    pub fn send_to(&self, session: usize, message: Message) {
        if let Some((_, output)) = self.controls.lock().unwrap().get(&session) {
            let _ = output.try_send(message);
        }
    }
    fn initial_state(&self, text_focus: bool) -> VecDeque<Message> {
        let mut messages: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .values()
            .filter(|m| m.kind != kind::MAC_INFO && (m.kind != kind::TEXT_FOCUS || text_focus))
            .cloned()
            .collect();
        messages.sort_by_key(|m| match m.kind {
            kind::MAC_INFO => 0,
            kind::APP_LIST => 1,
            kind::TEXT_FOCUS => 2,
            kind::CURSOR_SHAPE => 3,
            _ => 4,
        });
        messages.into()
    }
    /// Do not advance the per-device epoch or consume startup APP_LIST while
    /// the final writer would withhold it. Called by the upkeep tick.
    fn upkeep_initial(
        &self,
        epoch: &mut u64,
        initial: &mut VecDeque<Message>,
        text_focus: bool,
    ) -> Option<(bool, VecDeque<Message>)> {
        if self.lock_snapshot().reading.locked() || self.waiting_for_unlock_catalog() {
            return None;
        }
        let current = self.catalog_revision.load(Ordering::Acquire);
        let changed = *epoch != current;
        if changed {
            *epoch = current;
            *initial = self.initial_state(text_focus);
        }
        Some((changed, std::mem::take(initial)))
    }
    pub fn remove_device(&self, fingerprint: &str) -> Result<()> {
        let mut identity = self.identity.lock().unwrap();
        let previous = identity.devices.clone();
        identity.devices.retain(|d| d.fingerprint != fingerprint);
        if let Err(e) = identity.save_devices() {
            identity.devices = previous;
            return Err(e);
        }
        drop(identity);
        self.closing.send_modify(|n| *n += 1);
        tracing::info!("paired device removed");
        Ok(())
    }
    pub fn publish(&self, key: &str, message: Message) {
        if message.payload.len() > crate::stage2::CONTROL_CAP {
            return;
        }
        let mut state = if key.starts_with("app-icon:") {
            self.icons.lock().unwrap()
        } else {
            self.state.lock().unwrap()
        };
        if state.get(key).is_some_and(|m| m.payload == message.payload) {
            return;
        }
        let total: usize = state.values().map(|m| m.payload.len()).sum();
        if total - state.get(key).map_or(0, |m| m.payload.len()) + message.payload.len()
            > 16 * 1024 * 1024
        {
            return;
        }
        state.insert(key.into(), message.clone());
        drop(state);
        let _ = self.events.send(message);
    }
    pub fn next_display(&self) {
        #[cfg(windows)]
        {
            let mut intent = self.restore.lock().unwrap();
            if self.lock_snapshot().reading.protected() {
                return;
            }
            crate::displays::next();
            tracing::info!(
                display = crate::displays::selected_index() + 1,
                "desktop display selected"
            );
            let source = self.desired.lock().unwrap().source;
            if matches!(source, StreamSource::Desktop {}) {
                let source = intent.pick(source, Reading::Unlocked);
                let _ = self.restart_with_focus(source, true);
            } else {
                self.catalog.send_modify(|_| {});
            }
        }
    }
    pub fn select(&self, source: StreamSource) {
        if let Err(error) = self.try_select(source) {
            tracing::error!("source placement queue: {error:#}");
        }
    }
    fn clear_source(&self) -> Result<()> {
        let mut intent = self.restore.lock().unwrap();
        if self.has_sessions() {
            return Ok(());
        }
        intent.clear();
        self.desired.lock().unwrap().viewport_received = false;
        self.restart_with_focus(StreamSource::None {}, false)
    }
    fn try_select(&self, source: StreamSource) -> Result<()> {
        self.try_select_at(source, self.lock_snapshot().reading)
    }
    fn try_select_at(&self, source: StreamSource, arrived: Reading) -> Result<()> {
        let mut intent = self.restore.lock().unwrap();
        let reading = self.lock_snapshot().reading;
        let request = match source {
            StreamSource::Window { .. } => LockRequest::PickWindow,
            StreamSource::Desktop {} => LockRequest::PickDesktop,
            StreamSource::None {} => LockRequest::PickNone,
        };
        if lock_policy::decide(request, arrived, reading, true) == Decision::Refuse {
            return Ok(());
        }
        let source = intent.pick(source, reading);
        self.restart_with_focus(source, true)
    }
    pub fn restart(&self, source: StreamSource) -> Result<()> {
        let mut intent = self.restore.lock().unwrap();
        let source = if self.lock_snapshot().reading.locked()
            && matches!(source, StreamSource::Window { .. })
        {
            intent.lock_began(source);
            StreamSource::Desktop {}
        } else {
            source
        };
        self.restart_with_focus(source, false)
    }
    fn restart_with_focus(&self, source: StreamSource, selecting: bool) -> Result<()> {
        #[cfg(not(windows))]
        let _ = selecting;
        let mut d = self.desired.lock().unwrap();
        #[cfg(windows)]
        if let Some(input) = self.input.get() {
            input.fit(
                source,
                d.viewport_received.then(|| d.viewport.clone()),
                if selecting {
                    crate::input_policy::PlacementIntent::Pick
                } else {
                    crate::input_policy::PlacementIntent::Restart
                },
                d.settings.virtual_display && self.lock_snapshot().reading == Reading::Unlocked,
                d.viewport.fps.unwrap_or(60).min(d.settings.max_fps),
                d.generation + 1,
            )?;
        }
        d.source = source;
        d.generation += 1;
        let cleared_running = self.running.lock().unwrap().take().is_some();
        if matches!(source, StreamSource::None {}) {
            self.audio_revision.fetch_add(1, Ordering::AcqRel);
        }
        // Keep desired -> audio lock order, as in activate_audio. Revoke before
        // another thread can publish a picture or activate the new generation.
        self.clear_audio();
        drop(d);
        if cleared_running && let Ok(message) = self.settings_message(None) {
            self.publish("settings", message);
        }
        if matches!(source, StreamSource::None {}) {
            self.bitrate.lock().unwrap().reset();
        }
        self.reset_video_queue();
        self.catalog.send_modify(|_| {});
        Ok(())
    }
    fn reset_video_queue(&self) {
        // Source changes invalidate every queued access unit (PROTOCOL.md 5.2).
        for sink in self.sinks.lock().unwrap().values() {
            let mut q = sink.queue.lock().unwrap();
            q.batches.clear();
            q.waiting = true;
            q.recovery_pending = false;
            q.last_request = None;
            sink.notify.notify_one();
        }
        self.keyframe.store(true, Ordering::Release);
    }
    pub fn set_viewport(&self, viewport: Viewport) -> Result<()> {
        let mut desired = self.desired.lock().unwrap();
        let mut restarted = false;
        let mut cleared_running = false;
        if desired.viewport != viewport || !desired.viewport_received {
            let restart = desired.settings.virtual_display
                && matches!(desired.source, StreamSource::Window { .. });
            #[cfg(windows)]
            if let Some(input) = self.input.get() {
                input.fit(
                    desired.source,
                    Some(viewport.clone()),
                    crate::input_policy::PlacementIntent::Viewport,
                    desired.settings.virtual_display,
                    viewport.fps.unwrap_or(60).min(desired.settings.max_fps),
                    desired.generation + u64::from(restart),
                )?;
            }
            if restart {
                restarted = true;
                desired.generation += 1;
                cleared_running = self.running.lock().unwrap().take().is_some();
                self.clear_audio();
            }
        }
        desired.viewport_received = true;
        desired.viewport = viewport;
        drop(desired);
        if cleared_running && let Ok(message) = self.settings_message(None) {
            self.publish("settings", message);
        }
        if restarted {
            self.reset_video_queue();
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn video(&self, batch: Vec<Message>) {
        let generation = self.desired.lock().unwrap().generation;
        self.video_for_source(batch, generation);
    }
    pub fn video_for_source(&self, batch: Vec<Message>, generation: u64) {
        let d = self.desired.lock().unwrap();
        if d.generation != generation
            || (d.source == (StreamSource::None {}) && !self.lock_snapshot().reading.protected())
            || !batch.iter().any(|m| m.kind == kind::FRAME)
        {
            return;
        }
        self.video_generation.store(generation, Ordering::Release);
        drop(d);
        self.video_at(batch, Instant::now());
    }
    fn video_at(&self, batch: Vec<Message>, now: Instant) {
        let mut recovery = false;
        let mut congested = false;
        for sink in self.sinks.lock().unwrap().values() {
            recovery |= sink.push_at(batch.clone(), now);
            let q = sink.queue.lock().unwrap();
            congested |= q.batches.len() >= 8 || q.recovery_pending || recovery;
        }
        if recovery {
            self.keyframe.store(true, Ordering::Release);
        }
        if congested {
            let desired = self.desired.lock().unwrap().settings.bitrate;
            let mut rate = self.bitrate.lock().unwrap();
            let before = rate.bitrate(desired);
            rate.congested(desired, now);
            let bitrate = rate.bitrate(desired);
            if before != bitrate {
                tracing::info!(
                    bitrate,
                    "video queue congested; dropping dependent frames and requesting recovery"
                );
            }
        }
    }
    pub fn encode_bitrate(&self) -> u32 {
        let desired = self.desired.lock().unwrap().settings.bitrate;
        self.bitrate.lock().unwrap().bitrate(desired)
    }
    pub fn apply_settings(&self, change: &ChangeSettings) {
        let (before, after, restart) = {
            let mut d = self.desired.lock().unwrap();
            let before = d.settings.bitrate;
            let audio_before = d.settings.send_audio;
            let virtual_before = d.settings.virtual_display;
            let fps_before = d.settings.max_fps;
            d.settings.apply(change);
            if audio_before != d.settings.send_audio {
                self.audio_revision.fetch_add(1, Ordering::AcqRel);
                self.clear_audio();
            }
            (
                before,
                d.settings.bitrate,
                (virtual_before != d.settings.virtual_display
                    || (d.settings.virtual_display && fps_before != d.settings.max_fps))
                    .then_some(d.source),
            )
        };
        if let Some(source) = restart
            && let Err(e) = self.restart(source)
        {
            tracing::warn!("settings restart: {e:#}");
        }
        if before != after {
            tracing::info!(bitrate = after, "host bitrate cap changed");
        }
        if change.bitrate.is_some() {
            self.bitrate.lock().unwrap().reset();
        }
    }
    pub fn persist_settings(&self) -> Result<()> {
        let _write = self.settings_write.lock().unwrap();
        let settings = self.desired.lock().unwrap().settings.clone();
        let directory = self.identity.lock().unwrap().directory.clone();
        identity::atomic_write(
            &directory.join("settings.json"),
            &serde_json::to_vec_pretty(&settings)?,
        )
    }
    pub fn client_stats(&self, session: usize, stats: &ClientStats) {
        let desired = self.desired.lock().unwrap().settings.bitrate;
        let mut rate = self.bitrate.lock().unwrap();
        let before = rate.bitrate(desired);
        let mut samples = self.stats.lock().unwrap();
        let sample = samples.entry(session).or_default();
        let behind = sample.sample(
            desired,
            stats.frame_age_ms,
            stats.frame_age_max_ms,
            stats.rtt_ms,
            stats.rtt_max_ms,
            Instant::now(),
        );
        if behind {
            rate.congested(desired, Instant::now());
        }
        let after = rate.bitrate(desired);
        if after != before {
            tracing::info!(bitrate = after, "bitrate step from client stats");
        }
    }
    pub fn poll_recovery(&self) {
        self.poll_recovery_at(Instant::now());
    }
    fn poll_recovery_at(&self, now: Instant) {
        let mut blocked = false;
        for sink in self.sinks.lock().unwrap().values() {
            let mut q = sink.queue.lock().unwrap();
            if q.request_recovery(now) {
                self.keyframe.store(true, Ordering::Release);
            }
            blocked |= q.waiting || q.batches.len() >= 8;
        }
        if !blocked {
            let desired = self.desired.lock().unwrap().settings.bitrate;
            let mut rate = self.bitrate.lock().unwrap();
            let before = rate.bitrate(desired);
            rate.recover(desired, now);
            if before != rate.bitrate(desired) {
                tracing::info!(
                    bitrate = rate.bitrate(desired),
                    "bitrate step after recovery"
                );
                self.keyframe.store(true, Ordering::Release);
            }
        }
    }
    /// Pause encoder submission rather than discarding protected keyframes on a slow link.
    pub fn video_backed_up(&self) -> bool {
        self.sinks.lock().unwrap().values().any(|sink| {
            sink.queue
                .lock()
                .unwrap()
                .batches
                .iter()
                .filter(|b| b.iter().any(|m| m.kind == kind::FRAME && m.keyframe))
                .count()
                >= 4
        })
    }
    pub fn catalog_message(&self) -> Result<Message> {
        #[cfg(windows)]
        let displays = crate::displays::list();
        let windows = self.catalog.borrow().clone();
        Message::json(
            kind::WINDOW_LIST,
            &WindowList {
                mac_name: self.name.clone(),
                windows,
                active: self.desired.lock().unwrap().source,
                protocol: 1,
                host_version: env!("CARGO_PKG_VERSION").into(),
                clipboard: Some(1),
                locked: None,
                off_console: None,
                desktop_display_names: Some({
                    #[cfg(windows)]
                    {
                        displays.iter().map(|d| d.name.clone()).collect()
                    }
                    #[cfg(not(windows))]
                    {
                        vec![]
                    }
                }),
                desktop_displays: Some({
                    #[cfg(windows)]
                    {
                        displays.len().max(1)
                    }
                    #[cfg(not(windows))]
                    {
                        1
                    }
                }),
                desktop_display: Some({
                    #[cfg(windows)]
                    {
                        crate::displays::index_for(displays.len()) + 1
                    }
                    #[cfg(not(windows))]
                    {
                        1
                    }
                }),
            }
            .gated(
                if self.waiting_for_unlock_catalog() && !self.lock_snapshot().reading.locked() {
                    Reading::ScreenLocked
                } else {
                    self.lock_snapshot().reading
                },
            ),
        )
    }
    pub fn clear_audio(&self) {
        *self.audio_epoch.lock().unwrap() = None;
        for sink in self.audio_sinks.lock().unwrap().values() {
            sink.clear();
        }
    }
    pub fn audio_requested(&self) -> bool {
        let d = self.desired.lock().unwrap();
        self.audio_requested_for(&d)
    }
    fn audio_requested_for(&self, d: &Desired) -> bool {
        !self.lock_snapshot().reading.protected()
            && crate::audio::should_send(
                d.settings.send_audio,
                d.source != (StreamSource::None {}) && self.has_sessions(),
                !self.audio_sinks.lock().unwrap().is_empty(),
                self.shutdown.load(Ordering::Acquire),
            )
    }
    pub fn audio_wanted(&self) -> bool {
        let d = self.desired.lock().unwrap();
        self.audio_requested_for(&d)
            && self.video_generation.load(Ordering::Acquire) == d.generation
    }
    pub fn activate_audio(&self, generation: u64, revision: usize, epoch: u16) -> bool {
        let d = self.desired.lock().unwrap();
        if d.generation != generation
            || self.audio_revision.load(Ordering::Acquire) != revision
            || !self.audio_requested_for(&d)
            || self.video_generation.load(Ordering::Acquire) != d.generation
        {
            return false;
        }
        *self.audio_epoch.lock().unwrap() = Some(epoch);
        true
    }
    pub fn audio_packets(&self, epoch: u16, format: &Message, packet: Message) {
        if !self.audio_wanted() || *self.audio_epoch.lock().unwrap() != Some(epoch) {
            return;
        }
        for sink in self.audio_sinks.lock().unwrap().values() {
            sink.push(epoch, format, packet.clone());
        }
    }
    pub fn set_audio_note(&self, note: Option<String>) {
        let mut old = self.audio_note.lock().unwrap();
        if *old == note {
            return;
        }
        *old = note;
        drop(old);
        if let Ok(message) = self.settings_message(None) {
            self.publish("settings", message);
        }
    }
    pub fn set_virtual_status(&self, available: bool, on: bool, note: Option<String>) {
        let status = (available, on, note);
        let mut old = self.virtual_status.lock().unwrap();
        if *old == status {
            return;
        }
        *old = status;
        drop(old);
        if let Ok(message) = self.settings_message(None) {
            self.publish("settings", message);
        }
    }
    pub fn set_running(&self, generation: u64, stream: Option<RunningStream>) {
        let desired = self.desired.lock().unwrap();
        if desired.generation != generation {
            return;
        }
        let mut old = self.running.lock().unwrap();
        if *old == stream {
            return;
        }
        *old = stream;
        drop(old);
        drop(desired);
        if let Ok(message) = self.settings_message(None) {
            self.publish("settings", message);
        }
    }
    fn settings_message(&self, answering: Option<u64>) -> Result<Message> {
        let mut settings =
            HostSettings::new(self.desired.lock().unwrap().settings.clone(), answering);
        if settings.settings.send_audio {
            settings.audio_note = self.audio_note.lock().unwrap().clone();
        }
        let status = self.virtual_status.lock().unwrap();
        settings.virtual_display_available = status.0;
        settings.virtual_display_note = status.2.clone();
        settings.stream = self.running.lock().unwrap().clone().map(|mut s| {
            s.on_virtual_display = status.1;
            s
        });
        Message::json(kind::HOST_SETTINGS, &settings)
    }
    pub fn waiting_for_unlock_catalog(&self) -> bool {
        self.unlock_pending.lock().unwrap().is_some()
    }
    pub fn lock_snapshot(&self) -> Snapshot {
        *self.gate.lock().unwrap()
    }
    pub fn session_paired(&self, session: usize) -> bool {
        let fp = self
            .controls
            .lock()
            .unwrap()
            .get(&session)
            .map(|(fp, _)| fp.clone());
        fp.is_some_and(|fp| {
            self.identity
                .lock()
                .unwrap()
                .devices
                .iter()
                .any(|d| d.fingerprint == fp)
        })
    }
    pub fn refuse(&self, kind: u8) {
        let mut times = self.refused.lock().unwrap();
        if times
            .get(&kind)
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        {
            times.insert(kind, Instant::now());
            tracing::info!(
                kind,
                "Locked: refused a device request; the PC is locked or on its secure desktop."
            );
        }
    }
    pub fn set_lock_reading(&self, reading: Reading) {
        let initial;
        {
            // Remember the source under the same intent lock as picks, before a
            // peer can observe the new reading and submit a newer pick.
            let mut restore = self.restore.lock().unwrap();
            initial = !self.lock_established.swap(true, Ordering::AcqRel);
            let source = self.desired.lock().unwrap().source;
            let mut gate = self.gate.lock().unwrap();
            if gate.reading == reading && !initial {
                return;
            }
            let old = gate.reading;
            if reading == Reading::Unlocked {
                *self.unlock_pending.lock().unwrap() =
                    Some((restore.revision(), restore.pending()));
            }
            if reading.locked() || old.locked() {
                self.catalog_revision.fetch_add(1, Ordering::AcqRel);
            }
            gate.reading = reading;
            gate.epoch += 1;
            drop(gate);
            if reading.locked() && (!old.locked() || initial) {
                restore.lock_began(source);
            }
        }
        self.reset_video_queue();
        self.clear_audio();
        self.audio_revision.fetch_add(1, Ordering::AcqRel);
        if reading.locked() {
            self.media
                .lock()
                .unwrap()
                .retain(|_, m| m.kind != kind::THUMBNAIL);
        }
        match reading {
            Reading::Unlocked if initial => {}
            Reading::ScreenLocked => tracing::info!(
                "Locked: this PC's screen is locked; devices see only its lock screen, and only a paired device types at it."
            ),
            Reading::OffConsole => tracing::info!(
                "Locked: another session, or nobody, is on this PC's console; devices see none of this session and no device input is posted."
            ),
            Reading::Unlocked => tracing::info!(
                "Unlocked: this PC's screen is unlocked; devices see its windows again."
            ),
            Reading::SecureDesktop => tracing::info!(
                "Secure desktop: devices see the PC's secure desktop; only a paired device types at it."
            ),
        }
        if reading != Reading::Unlocked {
            self.catalog.send_modify(|_| {});
        }
    }
    /// Called after a fresh catalog read; the intent revision protects a newer pick.
    pub fn reconcile_lock(&self, listed: &[u32]) {
        self.reconcile_lock_at(listed, self.lock_snapshot());
    }
    pub fn reconcile_lock_at(&self, listed: &[u32], expected: Snapshot) {
        let mut intent = self.restore.lock().unwrap();
        if self.lock_snapshot() != expected {
            return;
        }
        let reading = expected.reading;
        if reading.locked() {
            if self.has_sessions()
                && matches!(
                    self.desired.lock().unwrap().source,
                    StreamSource::Window { .. }
                )
            {
                let _ = self.restart_with_focus(StreamSource::Desktop {}, false);
            }
            return;
        }
        if reading != Reading::Unlocked {
            return;
        }
        let pending = *self.unlock_pending.lock().unwrap();
        if let Some((revision, was_locked)) = pending {
            if self.lock_snapshot().reading.protected() {
                return;
            }
            if intent.revision() == revision && self.has_sessions() {
                // Commit restoration only when placement succeeds, keeping the encoder
                // behind the catalog barrier throughout the source change.
                let mut next_intent = intent.clone();
                let next = if was_locked {
                    next_intent.after_unlock(listed, revision)
                } else {
                    Some(self.desired.lock().unwrap().source)
                };
                if let Some(next) = next {
                    if self.restart_with_focus(next, false).is_err() {
                        return;
                    }
                    *intent = next_intent;
                }
            }
            *self.unlock_pending.lock().unwrap() = None;
            self.catalog.send_modify(|_| {});
        }
    }

    pub fn request_kind(&self, msg: &Message) -> LockRequest {
        match msg.kind {
            kind::SELECT_SOURCE => match serde_json::from_slice(&msg.payload) {
                Ok(StreamSource::Window { .. }) => LockRequest::PickWindow,
                Ok(StreamSource::Desktop {}) => LockRequest::PickDesktop,
                _ => LockRequest::PickNone,
            },
            kind::NEXT_DISPLAY => LockRequest::NextDisplay,
            kind::LAUNCH_APP => LockRequest::Launch,
            kind::WINDOW_COMMAND => LockRequest::WindowCommand,
            kind::PRESS_MENU_ITEM => LockRequest::Menu,
            kind::FETCH_MENU => {
                if serde_json::from_slice::<serde_json::Value>(&msg.payload)
                    .is_ok_and(|v| v.get("id").is_some_and(|id| !id.is_null()))
                {
                    LockRequest::Menu
                } else {
                    LockRequest::Other
                }
            }
            28 => LockRequest::Gesture,
            kind::CLIPBOARD => {
                if serde_json::from_slice::<serde_json::Value>(&msg.payload).is_ok_and(|v| {
                    v.get("text").is_some_and(|s| !s.is_null())
                        || v.get("image").is_some_and(|s| !s.is_null())
                }) {
                    LockRequest::ClipboardText
                } else {
                    LockRequest::Other
                }
            }
            kind::INPUT => LockRequest::Input {
                lets_go: serde_json::from_slice::<InputEvent>(&msg.payload)
                    .is_ok_and(|e| crate::input_policy::allowed_without_source(&e)),
            },
            _ => LockRequest::Other,
        }
    }
    pub fn locked_menu(&self, request: &Message) -> Result<Message> {
        let v: serde_json::Value = serde_json::from_slice(&request.payload)?;
        Message::json(
            kind::MAC_MENU,
            &serde_json::json!({"version":0,"answering":v["token"],"menus":[],"pressed":false,"note":"The PC is locked."}),
        )
    }
    /// The single outgoing gate, immediately before every session socket write.
    /// It also sanitizes lists/menu replies already queued before a transition.
    pub fn outgoing(&self, mut msg: Message) -> Option<Message> {
        let gate = self.lock_snapshot();
        if !gate.reading.locked()
            && self.waiting_for_unlock_catalog()
            && matches!(
                msg.kind,
                kind::WINDOW_LIST | kind::APP_LIST | kind::APP_ICON | kind::THUMBNAIL
            )
        {
            return None;
        }
        if matches!(msg.kind, kind::FRAME | kind::PARAMETER_SETS) {
            if !gate.allows_video(msg.video) {
                return None;
            }
        } else if lock_policy::withheld(msg.kind, Picture::Source, gate.reading) {
            return None;
        }
        if msg.kind == kind::WINDOW_LIST {
            let mut list: WindowList = serde_json::from_slice(&msg.payload).ok()?;
            if !gate.reading.locked()
                && !self.waiting_for_unlock_catalog()
                && list.locked == Some(true)
            {
                return self.catalog_message().ok();
            }
            list = list.gated(
                if self.waiting_for_unlock_catalog() && !gate.reading.locked() {
                    Reading::ScreenLocked
                } else {
                    gate.reading
                },
            );
            msg.payload = serde_json::to_vec(&list).ok()?;
        }
        if msg.kind == kind::MAC_MENU && gate.reading.protected() {
            let v: serde_json::Value = serde_json::from_slice(&msg.payload).ok()?;
            msg.payload=serde_json::to_vec(&serde_json::json!({"version":0,"answering":v["answering"],"menus":[],"pressed":false,"note":"The PC is locked."})).ok()?;
        }
        Some(msg)
    }
    pub fn open_pairing(&self, addresses: &[String]) -> Result<String> {
        let fingerprint = self.identity.lock().unwrap().fingerprint;
        let w = PairingWindow::new(&fingerprint);
        let code = format!("{} {} {}", &w.code[..4], &w.code[4..8], &w.code[8..]);
        let text = format!(
            "Pairing open for 5 minutes\nCode: {code}\nAddress: {}:7455\n{}\n",
            crate::stage2::address_literal(
                addresses
                    .first()
                    .map(String::as_str)
                    .unwrap_or("unavailable")
            ),
            w.link(&fingerprint, &self.name, addresses)
        );
        *self.pairing.lock().unwrap() = Some(w);
        println!("{text}");
        tracing::info!("pairing window opened");
        Ok(text)
    }
}
pub async fn listen(host: Arc<Host>) -> Result<()> {
    let config = tls::config(&host.identity.lock().unwrap())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("0.0.0.0:7455")
        .await
        .context("TCP 7455 is occupied; use 'pair' to open pairing on the running host")?;
    let ipv6 = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .and_then(|socket| {
        socket.set_only_v6(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&"[::]:7455".parse::<std::net::SocketAddr>().unwrap().into())?;
        socket.listen(128)?;
        TcpListener::from_std(socket.into())
    })
    .ok();
    tracing::info!("Listening on 0.0.0.0:7455; IPv6={}", ipv6.is_some());
    let admission = Arc::new(tokio::sync::Semaphore::new(10));
    #[cfg(windows)]
    let discovery = crate::discovery::Discovery::start(host.clone(), listener.local_addr()?.port());
    let mut closing = host.closing.subscribe();
    let mut maintenance = tokio::time::interval(Duration::from_secs(1));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        #[cfg(windows)]
        if crate::install::stop_requested() {
            host.request_shutdown();
        }
        if host.shutdown.load(Ordering::Acquire) {
            break;
        }
        let incoming = tokio::select! {
            v=listener.accept()=>Some(v),
            v=async {match &ipv6 { Some(l)=>l.accept().await,None=>std::future::pending().await }}=>Some(v),
            _=tokio::signal::ctrl_c()=>{host.request_shutdown(); break;},
            _=closing.changed()=>{if host.shutdown.load(Ordering::Acquire) {break;} None},
            _=maintenance.tick()=>{
                if host.shutdown.load(Ordering::Acquire) { break; }
                let mut id=host.identity.lock().unwrap();
                match Identity::read_devices(&id.directory) {Ok(devices)=>id.devices=devices,Err(e)=>tracing::warn!("devices reload: {e:#}")}
                let request=id.directory.join("pair.request");
                let requested=request.exists(); if requested {let _=std::fs::remove_file(request);}
                drop(id);
                if requested { let h=host.clone(); tokio::task::spawn_blocking(move || {
                    if let Err(e)=write_pairing_response(&h) {tracing::error!("pairing: {e:#}");}
                }); }
                None
            },
            Some(result)=tasks.join_next()=>{if let Err(e)=result {tracing::warn!("connection task: {e}");} None}
        };
        let Some(incoming) = incoming else { continue };
        let (stream, address) = match incoming {
            Ok(connection) => connection,
            Err(e) => {
                tracing::warn!("TCP accept failed; listener remains active: {e}");
                // Back off on resource failures as well as reset half-open connections.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = admission.clone().try_acquire_owned() else {
            continue;
        };
        let h = host.clone();
        let a = acceptor.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let result = async {
                stream.set_nodelay(true)?;
                socket2::SockRef::from(&stream).set_tcp_keepalive(
                    &socket2::TcpKeepalive::new()
                        .with_time(Duration::from_secs(5))
                        .with_interval(Duration::from_secs(2)),
                )?;
                let mut tls =
                    tokio::time::timeout(Duration::from_secs(4), a.accept(stream)).await??;
                let conn = tls.get_ref().1;
                let cert = conn
                    .peer_certificates()
                    .and_then(|c| c.first())
                    .context("client certificate missing")?;
                let fingerprint = identity::fingerprint(cert.as_ref())?;
                match conn.alpn_protocol() {
                    Some(b"sill-pair/1") => {
                        let msg = tokio::time::timeout(
                            Duration::from_secs(4),
                            Message::read(&mut tls, wire::PAIR_CAP),
                        )
                        .await??;
                        ensure!(
                            msg.kind == kind::PAIR_REQUEST && !msg.payload.is_empty(),
                            "expected PAIR_REQUEST"
                        );
                        let request: PairRequest = serde_json::from_slice(&msg.payload)?;
                        let answer = {
                            let mut id = h.identity.lock().unwrap();
                            let mut pairing = h.pairing.lock().unwrap();
                            let mut answer = pairing.as_mut().map_or_else(
                                || PairResult::failure("closed"),
                                |w| w.exchange(&request, &fingerprint, &id, &h.name, address.ip()),
                            );
                            if answer.ok {
                                let name = pairing::safe_text(&request.name, 64);
                                let model =
                                    request.model.as_ref().map(|s| pairing::safe_text(s, 64));
                                if let Err(e) = id.add_device(
                                    &fingerprint,
                                    if name.is_empty() {
                                        "Device".into()
                                    } else {
                                        name
                                    },
                                    model,
                                ) {
                                    tracing::error!("could not persist pairing: {e:#}");
                                    answer = PairResult::failure("closed");
                                }
                            }
                            answer
                        };
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            Message::json(kind::PAIR_RESULT, &answer)?.write(&mut tls),
                        )
                        .await??;
                        tokio::time::timeout(Duration::from_secs(4), tls.shutdown()).await??;
                    }
                    Some(b"sill/1") => {
                        if !h.identity.lock().unwrap().paired(&fingerprint) {
                            let goodbye = Message::json(kind::GOODBYE, &Goodbye {
                                reason: "removed".into(), message: None, reconnect: false,
                            })?;
                            tokio::time::timeout(Duration::from_secs(4), goodbye.write(&mut tls)).await??;
                            tokio::time::timeout(Duration::from_secs(4), tls.shutdown()).await??;
                            drain_peer(&mut tls).await;
                            tracing::info!(peer=%address, "session closed: unpaired or revoked device (removed)");
                        } else {
                            run_session(h.clone(), tls, fingerprint).await?;
                        }
                    }
                    _ => anyhow::bail!("unsupported ALPN"),
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(e) = result {
                tracing::warn!(peer=%address,"connection ended: {e:#}");
            }
        });
    }
    host.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    #[cfg(windows)]
    discovery.finish().await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}
pub fn write_pairing_response(host: &Host) -> Result<()> {
    let text = host.open_pairing(&crate::host_addresses())?;
    let path = host.identity.lock().unwrap().directory.join("pairing.dat");
    crate::identity::write_secret(&path, text.as_bytes())
}

async fn queue_control(sender: &tokio::sync::mpsc::Sender<Message>, msg: Message) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), sender.send(msg))
        .await
        .context("control enqueue timed out after 4 s")?
        .context("writer closed control channel")
}
async fn drain_peer(reader: &mut (impl tokio::io::AsyncRead + Unpin)) {
    // PROTOCOL.md 3.5: consume already queued HELLO/PING bytes before TCP close.
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        let mut bytes = [0u8; 4096];
        while let Ok(n) = reader.read(&mut bytes).await {
            if n == 0 {
                break;
            }
        }
    })
    .await;
}

fn goodbye_message(revoked: bool) -> Result<Message> {
    Message::json(
        kind::GOODBYE,
        &Goodbye {
            reason: if revoked { "removed" } else { "quit" }.into(),
            message: None,
            reconnect: !revoked,
        },
    )
}
struct SessionGuard {
    host: Arc<Host>,
    id: usize,
}
impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.host.sinks.lock().unwrap().remove(&self.id);
        {
            // Serialize the last-listener check and revocation with activate_audio.
            let _desired = self.host.desired.lock().unwrap();
            self.host.audio_sinks.lock().unwrap().remove(&self.id);
            if self.host.audio_sinks.lock().unwrap().is_empty() {
                self.host.audio_revision.fetch_add(1, Ordering::AcqRel);
                self.host.clear_audio();
            }
        }
        self.host.stats.lock().unwrap().remove(&self.id);
        self.host.bitrate.lock().unwrap().reset();
        if !self.host.has_sessions() {
            self.host.state.lock().unwrap().remove("focus");
        }
        self.host.connected.lock().unwrap().remove(&self.id);
        self.host.input_counts.lock().unwrap().remove(&self.id);
        self.host.controls.lock().unwrap().remove(&self.id);
        #[cfg(windows)]
        self.host.secure.release_session(self.id);
        #[cfg(windows)]
        {
            if let Some(input) = self.host.input.get() {
                input.release(self.id);
            }
            let (output, _) = tokio::sync::mpsc::channel(1);
            if let Some(tx) = self.host.features.get() {
                let _ = tx.try_send(crate::features::Request {
                    arrived: self.host.lock_snapshot(),
                    session: self.id,
                    kind: 255,
                    payload: vec![],
                    output: output.clone(),
                });
            }
            if let Some(tx) = self.host.clipboard.get() {
                let (done, _) = tokio::sync::oneshot::channel();
                let _ = tx.try_send(crate::clipboard_windows::Request {
                    arrived: self.host.lock_snapshot(),
                    session: self.id,
                    clip: None,
                    output,
                    done,
                });
            }
        }
        if !self.host.has_sessions()
            && let Err(error) = self.host.clear_source()
        {
            tracing::error!("disconnect source cleanup: {error:#}");
        }
    }
}
async fn write_messages(
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    mut controls: tokio::sync::mpsc::Receiver<Message>,
    mut media_rx: tokio::sync::mpsc::Receiver<Message>,
    writer_sink: Arc<VideoSink>,
    writer_host: Arc<Host>,
    session: usize,
) -> Result<()> {
    let audio_sink = writer_host
        .audio_sinks
        .lock()
        .unwrap()
        .get(&session)
        .cloned();
    let mut pending = VecDeque::new();
    let mut last_write = tokio::time::Instant::now();
    let mut cursor_sent = false;
    // Only a successful socket write confirms the format; popping a queue is not delivery.
    let mut sent_epoch = None;
    let mut audio_burst = 0usize;
    loop {
        let msg = if let Ok(msg) = controls.try_recv() {
            msg
        } else if let Some(msg) = pending.pop_front() {
            msg
        } else if let Some(batch) = (audio_burst >= 8).then(|| writer_sink.pop()).flatten() {
            audio_burst = 0;
            pending.extend(batch);
            continue;
        } else if let Some(batch) = audio_sink.as_ref().and_then(|s| s.pop(sent_epoch)) {
            audio_burst = (audio_burst + 1).min(8);
            pending.extend(batch);
            continue;
        } else if let Some(batch) = writer_sink.pop() {
            audio_burst = 0;
            pending.extend(batch);
            continue;
        } else if let Ok(msg) = media_rx.try_recv() {
            msg
        } else {
            tokio::select! { biased;
                msg=controls.recv()=>match msg {Some(msg)=>msg,None=>break},
                _=writer_sink.notify.notified()=>continue,
                _=async { match &audio_sink {Some(s)=>s.notify.notified().await, None=>std::future::pending().await} }=>continue,
                msg=media_rx.recv()=>match msg {Some(msg)=>msg,None=>continue},
                _=tokio::time::sleep_until(last_write + Duration::from_millis(30))=>{
                    if writer_host.desired.lock().unwrap().source != (StreamSource::None {}) {
                        Message::new(kind::TICK, vec![])
                    } else {
                        // No streaming: wait for a notification/control instead of spinning.
                        tokio::select! { biased;
                            msg=controls.recv()=>match msg {Some(msg)=>msg,None=>break},
                            _=writer_sink.notify.notified()=>continue,
                            msg=media_rx.recv()=>match msg {Some(msg)=>msg,None=>continue},
                        }
                    }
                },
            }
        };
        let mut format_epoch = None;
        if msg.kind == kind::AUDIO {
            if !writer_host.audio_wanted() {
                sent_epoch = None;
                continue;
            }
            let epoch = if msg.payload.first() == Some(&2) {
                msg.payload
                    .get(1..3)
                    .map(|b| u16::from_be_bytes([b[0], b[1]]))
            } else {
                serde_json::from_slice::<serde_json::Value>(
                    msg.payload.get(1..).unwrap_or_default(),
                )
                .ok()
                .and_then(|v| v["epoch"].as_u64())
                .map(|v| v as u16)
            };
            if epoch.is_none() || epoch != *writer_host.audio_epoch.lock().unwrap() {
                continue;
            }
            if msg.payload.first() == Some(&2) {
                if epoch != sent_epoch {
                    continue;
                }
            } else {
                format_epoch = epoch;
            }
        }
        let Some(msg) = writer_host.outgoing(msg) else {
            continue;
        };
        let goodbye = msg.kind == kind::GOODBYE;
        tokio::time::timeout(Duration::from_secs(4), msg.write(&mut writer))
            .await
            .context("socket write timed out after 4 s")??;
        if format_epoch.is_some() {
            sent_epoch = format_epoch;
        }
        last_write = tokio::time::Instant::now();
        if msg.kind == kind::CURSOR_SHAPE {
            if cursor_sent {
                tracing::debug!(session, "cursor shape sent");
            } else {
                tracing::info!(session, "first cursor shape sent for session");
                cursor_sent = true;
            }
        }
        if goodbye {
            tokio::time::timeout(Duration::from_secs(4), writer.shutdown()).await??;
            break;
        }
    }
    Ok::<_, anyhow::Error>(())
}

async fn run_session<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    host: Arc<Host>,
    mut stream: tokio_rustls::server::TlsStream<T>,
    fp: [u8; 32],
) -> Result<()> {
    let hello = tokio::time::timeout(
        Duration::from_secs(4),
        Message::read(&mut stream, wire::CLIENT_CAP),
    )
    .await??;
    ensure!(hello.kind == kind::HELLO, "expected HELLO");
    let hello: Hello = serde_json::from_slice(&hello.payload)?;
    tracing::info!(device=?hello.device, platform=?hello.platform, keys=?hello.keys, "session started");
    #[cfg(windows)]
    let key_mode = hello.key_mode();
    let mut catalog = host.catalog.subscribe();
    let mut events = host.events.subscribe();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(message) = host.outgoing(host.catalog_message()?) {
                message.write(&mut stream).await?;
                break;
            }
            catalog.changed().await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    tokio::time::timeout(
        Duration::from_secs(4),
        host.outgoing(host.settings_message(None)?)
            .context("settings gate")?
            .write(&mut stream),
    )
    .await??;
    let info = host.state.lock().unwrap().get("info").cloned();
    if let Some(info) = info {
        tokio::time::timeout(
            Duration::from_secs(4),
            host.outgoing(info)
                .context("identity gate")?
                .write(&mut stream),
        )
        .await??;
    }
    let id = host.next_session.fetch_add(1, Ordering::Relaxed);
    #[cfg(windows)]
    let mut input_failure = host
        .input
        .get()
        .ok_or_else(|| anyhow::anyhow!("input worker unavailable"))?
        .failed
        .clone();
    #[cfg(windows)]
    ensure!(!*input_failure.borrow(), "input worker stopped");
    let sink = Arc::new(VideoSink::default());
    sink.queue.lock().unwrap().waiting = true;
    {
        // Serialize new listeners with clear_source's last-listener check.
        let _intent = host.restore.lock().unwrap();
        host.sinks.lock().unwrap().insert(id, sink.clone());
    }
    host.bitrate.lock().unwrap().reset();
    host.connected.lock().unwrap().insert(
        id,
        pairing::safe_text(hello.device.as_deref().unwrap_or("Device"), 64),
    );
    host.input_counts.lock().unwrap().insert(id, 0);
    let mut guard = SessionGuard {
        host: host.clone(),
        id,
    };
    let _ = &mut guard;
    host.keyframe.store(true, Ordering::Release);
    let (mut reader, writer) = tokio::io::split(stream);
    let (control, controls) = tokio::sync::mpsc::channel::<Message>(64);
    host.controls
        .lock()
        .unwrap()
        .insert(id, (identity::encode(&fp), control.clone()));
    let (media_tx, media_rx) = tokio::sync::mpsc::channel::<Message>(4);
    if crate::audio::supported(hello.audio.as_deref()) {
        host.audio_sinks
            .lock()
            .unwrap()
            .insert(id, Arc::new(crate::audio::Sink::default()));
    }
    let writer_sink = sink.clone();
    let writer_host = host.clone();
    let mut write_task = tokio::spawn(write_messages(
        writer,
        controls,
        media_rx,
        writer_sink,
        writer_host,
        id,
    ));
    let mut initial = host.initial_state(hello.text_focus.is_some_and(|v| v >= 1));
    let mut closing = host.closing.subscribe();
    let mut writer_done = false;
    let mut sent_icons = HashMap::<String, [u8; 32]>::new();
    let mut upkeep = tokio::time::interval(Duration::from_millis(100));
    let mut sent_media = HashMap::<String, [u8; 32]>::new();
    let mut last_key = std::time::Instant::now() - Duration::from_secs(2);
    let mut last_received = Instant::now();
    let mut catalog_epoch = host.catalog_revision.load(Ordering::Acquire);
    let result=async {
        loop {
            let read=Message::read(&mut reader,wire::CLIENT_CAP);
            tokio::pin!(read);
            let msg=loop {tokio::select! {
                result=&mut read=>break result?,
                _=async {
                    #[cfg(windows)] {
                        loop {
                            match input_failure.changed().await {
                                Ok(()) if *input_failure.borrow() => break,
                                Ok(()) => {},
                                Err(_) => std::future::pending::<()>().await,
                            }
                        }
                    }
                    #[cfg(not(windows))] std::future::pending::<()>().await;
                }=>{anyhow::bail!("input delivery failed; see host log");},
                event=events.recv()=>{ match event {
                    Ok(message) if message.kind!=kind::APP_ICON && (message.kind!=kind::TEXT_FOCUS || hello.text_focus.is_some_and(|v| v >= 1))=>{queue_control(&control,message).await?;},
                    Err(broadcast::error::RecvError::Lagged(_))=>{initial=host.initial_state(hello.text_focus.is_some_and(|v| v >= 1)); if let Some(info)=host.state.lock().unwrap().get("info").cloned() {initial.push_front(info);} },
                    _=>{}
                } },
                _=catalog.changed()=>{queue_control(&control, host.catalog_message()?).await?;},
                writer=&mut write_task=>{
                    writer.context("writer task failed")??;
                    writer_done = true;
                    return Ok::<_,anyhow::Error>(());
                },
                _=closing.changed()=>{
                    let revoked=!host.identity.lock().unwrap().paired(&fp);
                    if revoked || host.shutdown.load(Ordering::Acquire) {
                        queue_control(&control, goodbye_message(revoked)?).await?;
                        return Ok::<_,anyhow::Error>(());
                    }
                },
                _=upkeep.tick()=>{
                    let revoked=!host.identity.lock().unwrap().paired(&fp);
                    if revoked || host.shutdown.load(Ordering::Acquire) {
                        queue_control(&control, goodbye_message(revoked)?).await?;
                        tracing::info!(session=id, reason=if revoked {"removed"} else {"quit"}, "session closing");
                        return Ok::<_,anyhow::Error>(());
                    }
                    ensure!(last_received.elapsed() <= Duration::from_secs(8), "client silent for more than 8 s");
                    let Some((changed, messages)) = host.upkeep_initial(&mut catalog_epoch, &mut initial, hello.text_focus.is_some_and(|v|v>=1)) else { continue; };
                    if changed { sent_icons.clear(); sent_media.clear(); }
                    for message in messages { queue_control(&control,message).await?; }
                    let icons=host.icons.lock().unwrap();
                    sent_icons.retain(|key,_|icons.contains_key(key));
                    for (key,msg) in icons.iter() {
                        use sha2::{Digest,Sha256};
                        let hash: [u8;32]=Sha256::digest(&msg.payload).into();
                        if sent_icons.get(key)==Some(&hash) {continue;}
                        if control.try_send(msg.clone()).is_ok() {sent_icons.insert(key.clone(),hash);}
                        break;
                    }
                    drop(icons);
                    let media=host.media.lock().unwrap();
                    sent_media.retain(|key, _| media.contains_key(key));
                    for (key,msg) in media.iter() {
                        use sha2::{Digest, Sha256};
                        let hash: [u8;32] = Sha256::digest(&msg.payload).into();
                        if sent_media.get(key)==Some(&hash) {continue;}
                        if (if msg.kind==kind::THUMBNAIL {media_tx.try_send(msg.clone())}else{control.try_send(msg.clone())}).is_ok() {
                            sent_media.insert(key.clone(),hash);
                        }
                        break;
                    }
                }
            }};
            last_received = Instant::now();
            let arrived = host.lock_snapshot();
            let paired = host.session_paired(id);
            let request = host.request_kind(&msg);
            let decision = lock_policy::decide(request, arrived.reading, host.lock_snapshot().reading, paired);
            if decision == Decision::Refuse {
                host.refuse(msg.kind);
                if matches!(msg.kind,kind::FETCH_MENU|kind::PRESS_MENU_ITEM) {queue_control(&control,host.locked_menu(&msg)?).await?;}
                continue;
            }
            match msg.kind {
                kind::PING=>{queue_control(&control, Message::new(kind::PONG,msg.payload)).await?;},
                kind::SELECT_SOURCE=>{
                    if let Ok(source)=serde_json::from_slice::<StreamSource>(&msg.payload) {
                        if let StreamSource::Window{id}=source && !host.catalog.borrow().iter().any(|w|w.id==id) {continue;}
                        host.try_select_at(source, arrived.reading)?;
                    }
                },
                kind::VIEWPORT=>{if let Ok(v)=serde_json::from_slice::<Viewport>(&msg.payload) && v.valid() {host.set_viewport(v)?;}},
                kind::INPUT=>{
                    #[cfg(windows)] crate::pointer::REMOTE_INPUT_SERIAL.fetch_add(1,Ordering::AcqRel);
                    *host.input_counts.lock().unwrap().entry(id).or_default()+=1;
                    if let Ok(event)=serde_json::from_slice::<InputEvent>(&msg.payload) {
                    #[cfg(windows)] { let desired=host.desired.lock().unwrap(); host.input.get().unwrap().apply(id,desired.source,event,arrived,paired,key_mode)?; }
                    #[cfg(not(windows))] let _=event;
                }},
                kind::KEYFRAME_REQUEST=>{if last_key.elapsed()>=Duration::from_secs(1) {last_key=std::time::Instant::now();host.keyframe.store(true,Ordering::Release);#[cfg(windows)] host.secure.request_frame();}},
                kind::NEXT_DISPLAY=>host.next_display(),
                #[cfg(windows)]
                kind::LAUNCH_APP | kind::WINDOW_COMMAND | kind::FETCH_MENU | kind::PRESS_MENU_ITEM=>{
                    if let Some(tx)=host.features.get() { let _=tx.try_send(crate::features::Request{arrived,session:id,kind:msg.kind,payload:msg.payload,output:control.clone()}); }
                },
                #[cfg(windows)]
                kind::CLIPBOARD=>{
                    if let Ok(clip)=serde_json::from_slice::<crate::stage2::Clipboard>(&msg.payload) && let Some(tx)=host.clipboard.get() {
                        let (done,receipt)=tokio::sync::oneshot::channel();
                        if tx.try_send(crate::clipboard_windows::Request{arrived,session:id,clip:Some(clip),output:control.clone(),done}).is_ok() { let _=tokio::time::timeout(Duration::from_secs(1),receipt).await; }
                    }
                },
                kind::CHANGE_SETTINGS=>{if let Ok(change)=serde_json::from_slice::<ChangeSettings>(&msg.payload) {
                    host.apply_settings(&change);
                    let h=host.clone();
                    match tokio::task::spawn_blocking(move || h.persist_settings()).await {
                        Ok(Ok(())) => {},
                        error => tracing::warn!(?error,"settings persistence failed"),
                    }
                    host.publish("settings",host.settings_message(None)?);
                    queue_control(&control, host.settings_message(Some(change.token))?).await?;
                }},
                kind::CLIENT_STATS=>{if let Ok(stats)=serde_json::from_slice::<ClientStats>(&msg.payload) {host.client_stats(id, &stats);}},
                _=>{},
            }
        }
    }.await;
    drop(control);
    drop(media_tx);
    if result.is_ok() && !writer_done {
        let finish = tokio::time::timeout(Duration::from_secs(4), &mut write_task).await;
        match finish {
            Ok(writer) => {
                writer.context("writer task failed during close")??;
            }
            Err(_) => {
                write_task.abort();
                let _ = write_task.await;
                anyhow::bail!("session close timed out waiting for writer");
            }
        }
    }
    if result.is_ok() {
        drain_peer(&mut reader).await;
    } else {
        // The select branch may already have consumed the JoinHandle's result.
        write_task.abort();
    }
    if let Err(e) = &result {
        tracing::warn!(session = id, "session closed: {e:#}");
    }

    result
}

impl Host {
    pub fn has_sessions(&self) -> bool {
        !self.sinks.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn batch(key: bool) -> Vec<Message> {
        let mut m = Message::new(kind::FRAME, vec![1]);
        m.keyframe = key;
        let mut out = vec![];
        if key {
            out.push(Message::new(kind::PARAMETER_SETS, vec![4, 3]));
        }
        out.push(m);
        out
    }
    #[test]
    fn source_and_viewport_transitions_publish_stream_null_without_encoder_help() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Window { id: 42 });
        let mut events = host.events.subscribe();
        let stream = RunningStream {
            width: 800,
            height: 800,
            fps: 60,
            mbps: 10,
            on_virtual_display: false,
        };
        let generation = host.desired.lock().unwrap().generation;
        host.set_running(generation, Some(stream.clone()));
        while events.try_recv().is_ok() {}
        host.select(StreamSource::None {});
        let message = events.try_recv().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&message.payload).unwrap();
        assert!(value["stream"].is_null());
        host.select(StreamSource::Window { id: 42 });
        host.desired.lock().unwrap().settings.virtual_display = true;
        let generation = host.desired.lock().unwrap().generation;
        host.set_running(generation, Some(stream));
        while events.try_recv().is_ok() {}
        host.set_viewport(Viewport {
            width: 1000.,
            height: 900.,
            ..Default::default()
        })
        .unwrap();
        let message = events.try_recv().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&message.payload).unwrap();
        assert!(value["stream"].is_null());
    }
    #[test]
    fn settings_persist_across_host_restart_and_capabilities_stay_truthful() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        let change:ChangeSettings=serde_json::from_value(serde_json::json!({"token":11,"maxFPS":120,"bitrate":150000000,"captureScale":2,"prioritizeSpeed":true,"sendAudio":true,"virtualDisplay":true,"directWireless":true,"virtualDesktop":true,"virtualDesktopApps":true})).unwrap();
        host.apply_settings(&change);
        host.persist_settings().unwrap();
        let reloaded = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        let settings = reloaded.desired.lock().unwrap().settings.clone();
        assert_eq!(settings.max_fps, 120);
        assert_eq!(settings.bitrate, 150000000);
        assert_eq!(settings.capture_scale, 2.);
        assert!(settings.prioritize_speed);
        assert!(settings.virtual_display);
        let state: serde_json::Value =
            serde_json::from_slice(&reloaded.settings_message(Some(11)).unwrap().payload).unwrap();
        assert_eq!(state["persistent"], true);
        assert_eq!(state["answering"], 11);
        assert_eq!(state["settings"]["sendAudio"], true);
        let list: serde_json::Value =
            serde_json::from_slice(&host.catalog_message().unwrap().payload).unwrap();
        assert_eq!(list["clipboard"], 1);
        assert_eq!(list["desktopDisplays"], 1);
    }
    #[test]
    fn virtual_setting_restarts_shared_source_and_reports_actual_placement() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Window { id: 42 });
        let first = host.desired.lock().unwrap().generation;
        let stream = RunningStream {
            width: 1132,
            height: 744,
            fps: 120,
            mbps: 30,
            on_virtual_display: false,
        };
        host.set_running(first, Some(stream.clone()));
        let value = || -> serde_json::Value {
            serde_json::from_slice(&host.settings_message(None).unwrap().payload).unwrap()
        };
        assert_eq!(value()["virtualDisplayAvailable"], false);
        assert_eq!(value()["stream"]["onVirtualDisplay"], false);
        assert!(
            value()["virtualDisplayNote"]
                .as_str()
                .unwrap()
                .contains("install")
        );
        host.apply_settings(
            &serde_json::from_value(serde_json::json!({"token":1,"virtualDisplay":true})).unwrap(),
        );
        let second = host.desired.lock().unwrap().generation;
        assert!(second > first);
        assert!(value()["stream"].is_null());
        host.set_running(first, Some(stream.clone())); // late encoder output cannot publish stats
        assert!(value()["stream"].is_null());
        host.set_virtual_status(true, true, None);
        host.set_running(second, Some(stream.clone()));
        assert_eq!(value()["stream"]["onVirtualDisplay"], true);
        let sink = Arc::new(VideoSink::default());
        sink.push(batch(false));
        host.sinks.lock().unwrap().insert(1, sink.clone());
        let viewport = Viewport {
            width: 744.,
            height: 1133.,
            ..Default::default()
        };
        host.set_viewport(viewport).unwrap();
        assert!(host.desired.lock().unwrap().generation > second);
        assert!(sink.pop().is_none());
        assert!(value()["stream"].is_null());
        host.set_virtual_status(true, false, Some("Window refused its move".into()));
        let generation = host.desired.lock().unwrap().generation;
        host.set_running(generation, Some(stream));
        assert_eq!(value()["settings"]["virtualDisplay"], true);
        assert_eq!(value()["stream"]["onVirtualDisplay"], false);
        assert_eq!(value()["virtualDisplayAvailable"], true);
        host.select(StreamSource::Desktop {});
        assert!(value()["stream"].is_null());
    }
    #[test]
    fn ordinary_viewports_keep_the_existing_source_generation() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Window { id: 42 });
        let generation = host.desired.lock().unwrap().generation;
        host.set_viewport(Viewport {
            width: 800.,
            height: 600.,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(host.desired.lock().unwrap().generation, generation);
    }
    #[test]
    fn static_window_polls_deferred_recovery_without_new_video() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        let sink = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, sink.clone());
        let now = Instant::now();
        for _ in 0..17 {
            host.video_at(batch(false), now);
        }
        assert!(host.keyframe.swap(false, Ordering::AcqRel));
        host.video_at(batch(true), now + Duration::from_millis(50));
        for _ in 0..16 {
            host.video_at(batch(false), now + Duration::from_millis(400));
        }
        assert!(!host.keyframe.load(Ordering::Acquire));
        host.poll_recovery_at(now + Duration::from_millis(999));
        assert!(!host.keyframe.load(Ordering::Acquire));
        host.poll_recovery_at(now + Duration::from_secs(1));
        assert!(host.keyframe.swap(false, Ordering::AcqRel));
        host.poll_recovery_at(now + Duration::from_secs(2));
        assert!(!host.keyframe.load(Ordering::Acquire));
        // Drain the slow writer and deliver the recovery keyframe, then resume bitrate.
        while sink.pop().is_some() {}
        host.video_at(batch(true), now + Duration::from_secs(2));
        host.poll_recovery_at(now + Duration::from_millis(5399));
        assert_eq!(host.encode_bitrate(), 11_250_000);
        host.poll_recovery_at(now + Duration::from_millis(5400));
        assert_eq!(host.encode_bitrate(), 14_062_500);
    }
    #[test]
    fn settings_bitrate_and_last_session_reset_congestion_cap() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        let now = Instant::now();
        host.bitrate.lock().unwrap().congested(15_000_000, now);
        let unrelated: ChangeSettings = serde_json::from_str(r#"{"token":1,"maxFPS":30}"#).unwrap();
        host.apply_settings(&unrelated);
        assert_eq!(host.encode_bitrate(), 11_250_000);
        let change: ChangeSettings =
            serde_json::from_str(r#"{"token":2,"bitrate":25000000}"#).unwrap();
        host.apply_settings(&change);
        assert_eq!(host.encode_bitrate(), 25_000_000);
        host.bitrate.lock().unwrap().congested(25_000_000, now);
        host.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        host.sinks
            .lock()
            .unwrap()
            .insert(2, Arc::new(VideoSink::default()));
        for id in [1, 2] {
            drop(SessionGuard {
                host: host.clone(),
                id,
            });
            assert_eq!(host.encode_bitrate(), 25_000_000);
        }
        host.bitrate.lock().unwrap().congested(25_000_000, now);
        host.select(StreamSource::None {});
        assert_eq!(host.encode_bitrate(), 25_000_000);
    }
    #[test]
    fn slow_video_requests_one_keyframe_and_preserves_protected_batches() {
        let q = VideoSink::default();
        assert!(!q.push(batch(true)));
        for _ in 0..15 {
            assert!(!q.push(batch(false)));
        }
        assert!(q.push(batch(false)));
        assert!(q.queue.lock().unwrap().waiting);
        for _ in 0..100 {
            assert!(!q.push(batch(false)));
        }
        assert_eq!(q.queue.lock().unwrap().batches.len(), 1);
        assert!(!q.push(batch(true)));
        assert!(!q.queue.lock().unwrap().waiting);
        for _ in 0..14 {
            assert!(!q.push(batch(false)));
        }
        assert!(!q.push(batch(false))); // next overflow is rate limited
        assert_eq!(q.pop().unwrap()[0].kind, kind::PARAMETER_SETS);
    }
    #[test]
    fn later_congestion_can_request_another_keyframe() {
        let q = VideoSink::default();
        let now = Instant::now();
        for _ in 0..16 {
            assert!(!q.push_at(batch(false), now));
        }
        assert!(q.push_at(batch(false), now));
        assert!(!q.push_at(batch(true), now));
        for _ in 0..15 {
            assert!(!q.push_at(batch(false), now));
        }
        assert!(q.push_at(batch(false), now + Duration::from_secs(1)));
    }
    #[test]
    fn protected_frames_backpressure_encoder_instead_of_closing_session() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Desktop {});
        let sink = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, sink.clone());
        for _ in 0..4 {
            host.video(batch(true));
        }
        assert!(host.video_backed_up());
        assert_eq!(sink.queue.lock().unwrap().batches.len(), 4);
        sink.pop();
        assert!(!host.video_backed_up());
    }
    #[test]
    fn congestion_reduces_bitrate_once_and_waiting_frames_do_not_retrigger() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Desktop {});
        host.keyframe.store(false, Ordering::Release);
        host.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        for _ in 0..17 {
            host.video(batch(false));
        }
        assert!(host.keyframe.swap(false, Ordering::AcqRel));
        assert_eq!(host.encode_bitrate(), 11_250_000);
        for _ in 0..100 {
            host.video(batch(false));
        }
        assert!(!host.keyframe.load(Ordering::Acquire));
        assert_eq!(host.encode_bitrate(), 11_250_000);
    }
    #[test]
    fn throttled_recovery_is_requested_later_once() {
        let sink = VideoSink::default();
        let now = Instant::now();
        for _ in 0..16 {
            sink.push_at(batch(false), now);
        }
        assert!(sink.push_at(batch(false), now));
        sink.push_at(batch(true), now);
        for _ in 0..15 {
            sink.push_at(batch(false), now);
        }
        assert!(!sink.push_at(batch(false), now));
        assert!(!sink.push_at(batch(false), now + Duration::from_millis(999)));
        assert!(sink.push_at(batch(false), now + Duration::from_secs(1)));
        assert!(!sink.push_at(batch(false), now + Duration::from_secs(2)));
    }
    #[tokio::test]
    async fn stalled_writer_keeps_control_capacity_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        host.select(StreamSource::Desktop {});
        let sink = Arc::new(VideoSink::default());
        let (control, controls) = tokio::sync::mpsc::channel(64);
        let (media, media_rx) = tokio::sync::mpsc::channel(4);
        let (writer, mut reader) = tokio::io::duplex(64);
        let mut large = batch(true);
        large.last_mut().unwrap().payload = vec![7; 128 * 1024];
        sink.push(large);
        let task = tokio::spawn(write_messages(writer, controls, media_rx, sink, host, 1));
        for i in 0..8 {
            control
                .send(Message::new(kind::PONG, vec![i]))
                .await
                .unwrap();
        }
        // The next keyframe write stalls while the peer reads nothing. Keepalive must not queue.
        tokio::time::sleep(Duration::from_millis(1900)).await;
        assert!(!task.is_finished());
        assert!(control.capacity() >= 56);
        for i in 0..4 {
            media
                .try_send(Message::new(kind::THUMBNAIL, vec![i]))
                .unwrap();
        }
        assert!(
            media
                .try_send(Message::new(kind::APP_ICON, vec![]))
                .is_err()
        );
        control
            .send(Message::new(kind::PONG, vec![42]))
            .await
            .unwrap();
        let mut pongs = 0;
        let mut saw_frame = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while pongs < 9 || !saw_frame {
                let msg = Message::read(&mut reader, 4 << 20).await.unwrap();
                if msg.kind == kind::PONG {
                    pongs += 1;
                }
                if msg.kind == kind::FRAME {
                    saw_frame = true;
                    assert!(msg.keyframe);
                }
            }
        })
        .await
        .unwrap();
        control
            .send(Message::new(kind::GOODBYE, vec![]))
            .await
            .unwrap();
        while Message::read(&mut reader, 4 << 20).await.unwrap().kind != kind::GOODBYE {}
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn android_session_startup_ping_settings_and_revoke() {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use tokio::io::AsyncWriteExt;
        let host_dir = tempfile::tempdir().unwrap();
        let device_dir = tempfile::tempdir().unwrap();
        let mut identity = identity::load(host_dir.path()).unwrap();
        let device = identity::load(device_dir.path()).unwrap();
        identity
            .add_device(&device.fingerprint, "Tablet".into(), None)
            .unwrap();
        let server_config = tls::config(&identity).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(identity.certificate.clone()))
            .unwrap();
        let host = Host::new(identity, "my-pc".into());
        host.catalog.send_replace(vec![WindowInfo {
            id: u32::MAX,
            title: "Notes".into(),
            app_name: "Notepad".into(),
            bundle_id: "notepad.exe".into(),
            width: 800,
            height: 600,
        }]);
        let mut client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![CertificateDer::from(device.certificate)],
            PrivatePkcs8KeyDer::from(device.private_key).into(),
        )
        .unwrap();
        client_config.alpn_protocols = vec![b"sill/1".to_vec()];
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_host = host.clone();
        let task = tokio::spawn(async move {
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
                .accept(server_io)
                .await
                .unwrap();
            run_session(server_host, tls, device.fingerprint).await
        });
        let mut client = tokio_rustls::TlsConnector::from(Arc::new(client_config))
            .connect("sill".try_into().unwrap(), client_io)
            .await
            .unwrap();
        Message::json(kind::HELLO, &serde_json::json!({"appVersion":"0.6.2","build":"8","protocol":1,"device":"Tablet","textFocus":1})).unwrap().write(&mut client).await.unwrap();
        assert_eq!(
            Message::read(&mut client, 4 << 20).await.unwrap().kind,
            kind::WINDOW_LIST
        );
        let settings = Message::read(&mut client, 4 << 20).await.unwrap();
        assert_eq!(settings.kind, kind::HOST_SETTINGS);
        assert_eq!(
            serde_json::from_slice::<HostSettings>(&settings.payload)
                .unwrap()
                .os
                .as_deref(),
            Some("windows")
        );
        assert_eq!(
            serde_json::from_slice::<HostSettings>(&settings.payload)
                .unwrap()
                .settings
                .bitrate,
            15_000_000
        );
        Message::new(255, vec![1, 2, 3])
            .write(&mut client)
            .await
            .unwrap();
        for size in [8, 16] {
            let payload = vec![42; size];
            Message::new(kind::PING, payload.clone())
                .write(&mut client)
                .await
                .unwrap();
            assert_eq!(next_kind(&mut client, kind::PONG).await.payload, payload);
        }
        Message::json(
            kind::CHANGE_SETTINGS,
            &serde_json::json!({"token":7,"maxFPS":30,"bitrate":8_000_000,"captureScale":2}),
        )
        .unwrap()
        .write(&mut client)
        .await
        .unwrap();
        let settings = next_kind(&mut client, kind::HOST_SETTINGS).await;
        let settings: HostSettings = serde_json::from_slice(&settings.payload).unwrap();
        assert_eq!(settings.answering, Some(7));
        assert_eq!(settings.settings.max_fps, 30);
        Message::json(kind::SELECT_SOURCE, &StreamSource::Window { id: u32::MAX })
            .unwrap()
            .write(&mut client)
            .await
            .unwrap();
        let list = next_kind(&mut client, kind::WINDOW_LIST).await;
        assert_eq!(
            serde_json::from_slice::<WindowList>(&list.payload)
                .unwrap()
                .active,
            StreamSource::Window { id: u32::MAX }
        );
        // Fragments must survive intervening TICKs (PROTOCOL.md 3.1).
        let ping = Message::new(kind::PING, vec![9; 16]);
        let header = ping.header().unwrap();
        client.write_all(&header[..5]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.write_all(&header[5..]).await.unwrap();
        client.write_all(&ping.payload).await.unwrap();
        assert_eq!(
            next_kind(&mut client, kind::PONG).await.payload,
            vec![9; 16]
        );
        host.identity.lock().unwrap().devices.clear();
        let goodbye = next_kind(&mut client, kind::GOODBYE).await;
        assert_eq!(
            serde_json::from_slice::<Goodbye>(&goodbye.payload)
                .unwrap()
                .reason,
            "removed"
        );
        assert!(Message::read(&mut client, 4 << 20).await.is_err());
        task.await.unwrap().unwrap();
        assert!(!host.has_sessions());
        assert_eq!(host.desired.lock().unwrap().source, StreamSource::None {});
    }
    async fn next_kind(
        stream: &mut tokio_rustls::client::TlsStream<tokio::io::DuplexStream>,
        kind: u8,
    ) -> Message {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let m = Message::read(stream, 4 << 20).await.unwrap();
                if m.kind == kind {
                    return m;
                }
            }
        })
        .await
        .unwrap()
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    fn host() -> (tempfile::TempDir, Arc<Host>) {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "host".into());
        (dir, host)
    }
    #[test]
    fn goodbye_uses_android_quit_and_removed_reasons() {
        for (revoked, reason) in [(false, "quit"), (true, "removed")] {
            let msg = goodbye_message(revoked).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
            assert_eq!(msg.kind, kind::GOODBYE);
            assert_eq!(value["reason"], reason);
            assert_eq!(value["reconnect"], !revoked);
        }
    }
    #[test]
    fn icons_cannot_evict_singletons_and_focus_generation_zero_is_excluded() {
        let (_dir, host) = host();
        for i in 0..18 {
            host.publish(
                &format!("app-icon:{i}"),
                Message::new(kind::APP_ICON, vec![1; crate::stage2::CONTROL_CAP]),
            );
        }
        host.publish("apps", Message::new(kind::APP_LIST, b"[]".to_vec()));
        host.publish("focus", Message::new(kind::TEXT_FOCUS, b"{}".to_vec()));
        host.publish("info", Message::new(kind::MAC_INFO, b"{}".to_vec()));
        let initial = host.initial_state(false);
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].kind, kind::APP_LIST);
        assert_eq!(host.state.lock().unwrap().len(), 3);
        assert_eq!(host.icons.lock().unwrap().len(), 16);
    }
    #[test]
    fn clients_have_independent_latency_baselines_and_stats_do_not_request_idr() {
        let (_dir, host) = host();
        let stats = |age, rtt| ClientStats {
            fps: 60,
            device: "Tablet".into(),
            audio_behind_ms: None,
            audio_late: None,
            frame_age_ms: age,
            frame_age_max_ms: None,
            rtt_ms: rtt,
            rtt_max_ms: None,
        };
        host.keyframe.store(false, Ordering::Release);
        host.client_stats(1, &stats(20, 5));
        host.client_stats(2, &stats(2000, 300));
        assert_eq!(host.encode_bitrate(), 15_000_000);
        host.client_stats(2, &stats(2400, 500));
        assert_eq!(host.encode_bitrate(), 11_250_000);
        assert!(!host.keyframe.load(Ordering::Acquire));
    }
    #[test]
    fn initial_join_waiting_does_not_cut_bitrate() {
        let (_dir, host) = host();
        let sink = Arc::new(VideoSink::default());
        sink.queue.lock().unwrap().waiting = true;
        host.sinks.lock().unwrap().insert(1, sink);
        host.video(vec![Message::new(kind::FRAME, vec![1])]);
        assert_eq!(host.encode_bitrate(), 15_000_000);
    }
    #[test]
    fn failed_removal_persistence_keeps_device_and_does_not_notify() {
        let (dir, host) = host();
        let fp = [2; 32];
        host.identity
            .lock()
            .unwrap()
            .add_device(&fp, "device".into(), None)
            .unwrap();
        let fingerprint = identity::encode(&fp);
        // Make the target parent a regular file so persistence must fail on all platforms.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        host.identity.lock().unwrap().directory = blocker;
        let observer = host.closing.subscribe();
        assert!(host.remove_device(&fingerprint).is_err());
        assert!(host.identity.lock().unwrap().paired(&fp));
        assert!(!observer.has_changed().unwrap());
    }
}

#[cfg(test)]
mod audio_tests {
    use super::*;
    use crate::{audio, audio_encoder::EldEncoder};
    fn fixture() -> (tempfile::TempDir, Arc<Host>, Arc<audio::Sink>) {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "host".into());
        let sink = Arc::new(audio::Sink::default());
        host.audio_sinks.lock().unwrap().insert(1, sink.clone());
        (dir, host, sink)
    }
    fn enabled(host: &Host, on: bool) {
        host.apply_settings(
            &serde_json::from_value(serde_json::json!({"token":1,"sendAudio":on})).unwrap(),
        );
    }
    fn assert_revocation_holds_desired(change: impl FnOnce(Arc<Host>) + Send + 'static) {
        let (_dir, host, sink) = fixture();
        host.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        // Keep a legacy video listener so dropping listener 1 does not select None.
        host.sinks
            .lock()
            .unwrap()
            .insert(2, Arc::new(VideoSink::default()));
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        host.video(vec![Message::new(kind::FRAME, vec![1])]);
        let generation = host.desired.lock().unwrap().generation;
        let revision = host.audio_revision.load(Ordering::Acquire);
        assert!(host.activate_audio(generation, revision, 9));
        let format = audio::format(&EldEncoder::new(480).unwrap(), 9, None).unwrap();
        sink.push(9, &format, audio::packet(9, 0, true, 0., &[7]).unwrap());

        // Suspend revocation at the epoch lock. The new desired state must stay
        // inaccessible until revocation finishes, including its queue clearing.
        let epoch = host.audio_epoch.lock().unwrap();
        let worker_host = host.clone();
        let worker = std::thread::spawn(move || change(worker_host));
        let deadline = Instant::now() + Duration::from_secs(2);
        while host.audio_revision.load(Ordering::Acquire) == revision && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let reached_revocation = host.audio_revision.load(Ordering::Acquire) != revision;
        let mut held_desired = reached_revocation;
        // Give the mutator time to release desired if it has the old unlocked gap.
        let deadline = Instant::now() + Duration::from_millis(25);
        while held_desired && Instant::now() < deadline {
            held_desired = matches!(
                host.desired.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(epoch);
        worker.join().unwrap();
        assert!(reached_revocation, "mutator did not reach revocation");
        assert!(held_desired, "desired was exposed before audio revocation");
        assert_eq!(*host.audio_epoch.lock().unwrap(), None);
        // A removed listener is no longer in clear_audio's map.
        if host.audio_sinks.lock().unwrap().contains_key(&1) {
            assert!(sink.pop(None).is_none());
        }
    }
    #[test]
    fn source_revocation_holds_desired_until_audio_is_cleared() {
        assert_revocation_holds_desired(|host| host.select(StreamSource::None {}));
    }
    #[test]
    fn settings_revocation_holds_desired_until_audio_is_cleared() {
        assert_revocation_holds_desired(|host| enabled(&host, false));
    }
    #[test]
    fn last_audio_listener_revocation_holds_desired() {
        assert_revocation_holds_desired(|host| drop(SessionGuard { host, id: 1 }));
    }
    #[test]
    fn actual_session_picture_settings_and_generation_gate_audio() {
        let (_dir, host, sink) = fixture();
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        assert!(!host.audio_requested()); // no live session
        host.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        assert!(host.audio_requested());
        assert!(!host.audio_wanted()); // picture first
        host.video(vec![Message::new(kind::FRAME, vec![1])]);
        assert!(host.audio_wanted());
        let generation = host.desired.lock().unwrap().generation;
        assert!(host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 1));
        let format = audio::format(&EldEncoder::new(480).unwrap(), 1, None).unwrap();
        let packet = audio::packet(1, 0, true, wire::now(), &[1, 2]).unwrap();
        host.audio_packets(1, &format, packet.clone());
        host.audio_packets(1, &format, packet.clone()); // burst, not a control send
        assert_eq!(
            sink.pop(None).unwrap(),
            vec![format.clone(), packet.clone()]
        );
        assert_eq!(sink.pop(Some(1)).unwrap(), vec![packet.clone()]);
        assert!(sink.pop(None).is_none());
        host.audio_packets(1, &format, packet.clone());
        let revision = host.audio_revision.load(Ordering::Acquire);
        enabled(&host, false);
        assert_eq!(host.audio_revision.load(Ordering::Acquire), revision + 1);
        assert!(!host.audio_wanted());
        assert!(sink.pop(None).is_none());
        enabled(&host, true);
        assert!(host.audio_wanted());
        assert!(!host.activate_audio(generation, revision, 1));
        host.select(StreamSource::Window { id: 42 });
        assert!(!host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 1));
        host.video_for_source(vec![Message::new(kind::FRAME, vec![1])], generation);
        assert!(!host.audio_wanted());
        host.audio_packets(1, &format, packet);
        assert!(sink.pop(None).is_none());
        host.select(StreamSource::None {});
        assert!(!host.audio_requested());
        host.select(StreamSource::Desktop {});
        host.video(vec![]);
        host.shutdown.store(true, Ordering::Release);
        assert!(!host.audio_wanted());
    }
    #[test]
    fn reselects_and_same_process_switches_need_a_picture_from_the_new_generation() {
        let (_dir, host, _) = fixture();
        host.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        enabled(&host, true);
        let picture = || vec![Message::new(kind::FRAME, vec![1])];
        host.select(StreamSource::Desktop {});
        host.video(picture());
        assert!(host.audio_wanted());
        for source in [
            StreamSource::None {},
            StreamSource::Desktop {},
            StreamSource::Desktop {},
            StreamSource::Window { id: 1 },
            StreamSource::Window { id: 2 },
            StreamSource::Window { id: 1 },
        ] {
            let old = host.desired.lock().unwrap().generation;
            host.select(source);
            let generation = host.desired.lock().unwrap().generation;
            let revision = host.audio_revision.load(Ordering::Acquire);
            assert!(!host.audio_wanted());
            assert!(!host.activate_audio(generation, revision, 1));
            host.video_for_source(picture(), old);
            host.video(vec![Message::new(kind::PARAMETER_SETS, vec![1])]);
            assert!(!host.audio_wanted());
            host.video(picture());
            let wanted = source != (StreamSource::None {});
            assert_eq!(host.audio_wanted(), wanted);
            assert_eq!(host.activate_audio(generation, revision, 1), wanted);
        }
        host.audio_sinks.lock().unwrap().clear();
        let generation = host.desired.lock().unwrap().generation;
        assert!(!host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 1));
    }
    #[test]
    fn legacy_settings_load_audio_defaults_and_live_note_persisted_switch() {
        let (dir, host, _) = fixture();
        let mut legacy = serde_json::to_value(Settings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("sendAudio");
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let reloaded = Host::new(identity::load(dir.path()).unwrap(), "host".into());
        assert!(!reloaded.desired.lock().unwrap().settings.send_audio);
        host.set_audio_note(Some("Device unavailable".into()));
        let state: HostSettings =
            serde_json::from_slice(&host.settings_message(None).unwrap().payload).unwrap();
        assert_eq!(state.audio_note, None);
        enabled(&host, true);
        host.persist_settings().unwrap();
        let state: HostSettings =
            serde_json::from_slice(&host.settings_message(Some(2)).unwrap().payload).unwrap();
        assert_eq!(state.audio_note.as_deref(), Some("Device unavailable"));
        assert_eq!(state.answering, Some(2));
        let reloaded = Host::new(identity::load(dir.path()).unwrap(), "host".into());
        assert!(reloaded.desired.lock().unwrap().settings.send_audio);
    }
    #[tokio::test]
    async fn writer_prioritizes_control_then_audio_over_queued_video_and_wakes_for_audio() {
        let (_dir, host, sink) = fixture();
        let video = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, video.clone());
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        let mut picture = Message::new(kind::FRAME, vec![1]);
        picture.keyframe = true;
        host.video(vec![picture.clone()]);
        let generation = host.desired.lock().unwrap().generation;
        assert!(host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 9));
        let (control, controls) = tokio::sync::mpsc::channel(64);
        let (_media, media_rx) = tokio::sync::mpsc::channel(4);
        let (writer, mut reader) = tokio::io::duplex(4096);
        control
            .try_send(Message::new(kind::PONG, vec![42]))
            .unwrap();
        let format = audio::format(&EldEncoder::new(480).unwrap(), 9, None).unwrap();
        let first = audio::packet(9, 0, true, wire::now() - 3600., &[7; 100]).unwrap();
        host.audio_packets(9, &format, first.clone());
        let task = tokio::spawn(write_messages(
            writer,
            controls,
            media_rx,
            video,
            host.clone(),
            1,
        ));
        assert_eq!(
            Message::read(&mut reader, 4096).await.unwrap().kind,
            kind::PONG
        );
        assert_eq!(
            Message::read(&mut reader, 4096).await.unwrap().payload,
            format.payload
        );
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), first);
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), picture);
        // No video/control wakes the writer: the audio notification alone must wake it.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = audio::packet(9, 1, false, wire::now(), &[8; 100]).unwrap();
        assert!(sink.push(9, &format, second.clone()));
        let got = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                let msg = Message::read(&mut reader, 4096).await.unwrap();
                if msg.kind == kind::AUDIO {
                    break msg;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(got, second);
        enabled(&host, false);
        // Even a packet already handed to the writer cannot pass the live policy gate.
        sink.push(
            9,
            &format,
            audio::packet(9, 2, false, wire::now(), &[9]).unwrap(),
        );
        control
            .send(Message::new(kind::PONG, vec![43]))
            .await
            .unwrap();
        loop {
            let msg = Message::read(&mut reader, 4096).await.unwrap();
            assert_ne!(msg.kind, kind::AUDIO);
            if msg.kind == kind::PONG {
                break;
            }
        }
        control.send(goodbye_message(false).unwrap()).await.unwrap();
        while Message::read(&mut reader, 4096).await.unwrap().kind != kind::GOODBYE {}
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn writer_yields_to_video_after_eight_audio_packets() {
        let (_dir, host, sink) = fixture();
        let video = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, video.clone());
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        let parameters = Message::new(kind::PARAMETER_SETS, vec![4, 3]);
        let mut picture = Message::new(kind::FRAME, vec![1]);
        picture.keyframe = true;
        for _ in 0..2 {
            host.video(vec![parameters.clone(), picture.clone()]);
        }
        let generation = host.desired.lock().unwrap().generation;
        assert!(host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 9));
        let format = audio::format(&EldEncoder::new(480).unwrap(), 9, None).unwrap();
        for seq in 0..17 {
            sink.push(
                9,
                &format,
                audio::packet(9, seq, seq == 0, 0., &[7]).unwrap(),
            );
        }
        let (control, controls) = tokio::sync::mpsc::channel(4);
        let (_media, media_rx) = tokio::sync::mpsc::channel(4);
        let pong = Message::new(kind::PONG, vec![42]);
        control.try_send(pong.clone()).unwrap();
        let (writer, mut reader) = tokio::io::duplex(4096);
        let task = tokio::spawn(write_messages(writer, controls, media_rx, video, host, 1));
        tokio::time::timeout(Duration::from_secs(2), async {
            assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), pong);
            assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), format);
            for group in 0..2 {
                for offset in 0..8 {
                    let packet = Message::read(&mut reader, 4096).await.unwrap();
                    assert_eq!(packet.kind, kind::AUDIO);
                    assert_eq!(packet.payload[0], 2);
                    assert_eq!(
                        packet,
                        audio::packet(9, group * 8 + offset, group + offset == 0, 0., &[7])
                            .unwrap()
                    );
                }
                assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), parameters);
                assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), picture);
            }
            assert_eq!(
                Message::read(&mut reader, 4096).await.unwrap(),
                audio::packet(9, 16, false, 0., &[7]).unwrap()
            );
            control.send(goodbye_message(false).unwrap()).await.unwrap();
            while Message::read(&mut reader, 4096).await.unwrap().kind != kind::GOODBYE {}
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn writer_resends_format_after_an_epoch_gate_dropped_the_previous_batch() {
        let (_dir, host, sink) = fixture();
        let video = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, video.clone());
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        host.video(vec![Message::new(kind::FRAME, vec![1])]);
        let generation = host.desired.lock().unwrap().generation;
        let revision = host.audio_revision.load(Ordering::Acquire);
        assert!(host.activate_audio(generation, revision, 8));
        let format = audio::format(&EldEncoder::new(480).unwrap(), 9, None).unwrap();
        let packet = audio::packet(9, 1, true, wire::now(), &[7]).unwrap();
        // Simulate audio already queued when its live epoch was revoked.
        sink.push(9, &format, packet.clone());
        video.queue.lock().unwrap().batches.clear();
        let (control, controls) = tokio::sync::mpsc::channel(4);
        let (media, media_rx) = tokio::sync::mpsc::channel(4);
        let sentinel = Message::new(kind::THUMBNAIL, vec![42]);
        media.try_send(sentinel.clone()).unwrap();
        let (writer, mut reader) = tokio::io::duplex(4096);
        let task = tokio::spawn(write_messages(
            writer,
            controls,
            media_rx,
            video,
            host.clone(),
            1,
        ));
        // Media comes after audio: this proves the stale format/packet have both passed the gate.
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), sentinel);
        assert!(host.activate_audio(generation, revision, 9));
        host.audio_packets(9, &format, packet.clone());
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), format);
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), packet);
        control.send(goodbye_message(false).unwrap()).await.unwrap();
        while Message::read(&mut reader, 4096).await.unwrap().kind != kind::GOODBYE {}
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn writer_finishes_video_batch_before_audio_but_controls_can_interrupt() {
        let (_dir, host, sink) = fixture();
        let video = Arc::new(VideoSink::default());
        host.sinks.lock().unwrap().insert(1, video.clone());
        enabled(&host, true);
        host.select(StreamSource::Desktop {});
        let parameters = Message::new(kind::PARAMETER_SETS, vec![4, 3]);
        let mut picture = Message::new(kind::FRAME, vec![1]);
        picture.keyframe = true;
        host.video(vec![parameters.clone(), picture.clone()]);
        let generation = host.desired.lock().unwrap().generation;
        assert!(host.activate_audio(generation, host.audio_revision.load(Ordering::Acquire), 9));
        let (control, controls) = tokio::sync::mpsc::channel(4);
        let (_media, media_rx) = tokio::sync::mpsc::channel(4);
        let (writer, mut reader) = tokio::io::duplex(1);
        let task = tokio::spawn(write_messages(
            writer,
            controls,
            media_rx,
            video,
            host.clone(),
            1,
        ));
        let mut prefix = [0];
        reader.read_exact(&mut prefix).await.unwrap();
        assert_eq!(prefix, [kind::PARAMETER_SETS]);
        // The first message is blocked halfway through its header; its FRAME is still pending.
        let format = audio::format(&EldEncoder::new(480).unwrap(), 9, None).unwrap();
        let packet = audio::packet(9, 0, true, wire::now(), &[7]).unwrap();
        sink.push(9, &format, packet.clone());
        let pong = Message::new(kind::PONG, vec![42]);
        control.send(pong.clone()).await.unwrap();
        let mut rest = vec![0; wire::HEADER_LEN - 1 + parameters.payload.len()];
        reader.read_exact(&mut rest).await.unwrap();
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), pong);
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), picture);
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), format);
        assert_eq!(Message::read(&mut reader, 4096).await.unwrap(), packet);
        control.send(goodbye_message(false).unwrap()).await.unwrap();
        while Message::read(&mut reader, 4096).await.unwrap().kind != kind::GOODBYE {}
        task.await.unwrap().unwrap();
    }
}

#[cfg(test)]
mod stage4b_tests {
    use super::*;
    fn host() -> (tempfile::TempDir, Arc<Host>) {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(identity::load(dir.path()).unwrap(), "my-pc".into());
        (dir, host)
    }
    fn window(id: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: "private title".into(),
            app_name: "private app".into(),
            bundle_id: "private.exe".into(),
            width: 800,
            height: 600,
        }
    }
    #[test]
    fn last_disconnect_during_uac_clears_source_without_a_device_pick() {
        let (_dir, h) = host();
        h.select(StreamSource::Window { id: 7 });
        h.desired.lock().unwrap().viewport_received = true;
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        h.set_lock_reading(Reading::SecureDesktop);
        h.select(StreamSource::None {}); // device picks remain refused
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 7 }
        );
        drop(SessionGuard {
            host: h.clone(),
            id: 1,
        });
        assert!(!h.has_sessions());
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::None {});
        assert!(!h.desired.lock().unwrap().viewport_received);
        assert!(!h.restore.lock().unwrap().pending());
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[7]);
        h.sinks
            .lock()
            .unwrap()
            .insert(2, Arc::new(VideoSink::default()));
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::None {});
    }
    #[test]
    fn delayed_last_disconnect_cleanup_preserves_a_new_listeners_source_and_viewport() {
        let (_dir, h) = host();
        h.select(StreamSource::Window { id: 7 });
        h.desired.lock().unwrap().viewport_received = true;
        h.set_lock_reading(Reading::SecureDesktop);
        h.sinks
            .lock()
            .unwrap()
            .insert(2, Arc::new(VideoSink::default()));
        // An old SessionGuard already observed zero listeners before this
        // connection arrived. clear_source must recheck under the restore lock.
        let pending = h.restore.lock().unwrap().pending();
        h.clear_source().unwrap();
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 7 }
        );
        assert!(h.desired.lock().unwrap().viewport_received);
        assert_eq!(h.restore.lock().unwrap().pending(), pending);
    }
    #[test]
    fn none_before_lock_stays_none_after_unlock_with_a_connected_device() {
        for reading in [Reading::ScreenLocked, Reading::OffConsole] {
            let (_dir, h) = host();
            h.sinks
                .lock()
                .unwrap()
                .insert(1, Arc::new(VideoSink::default()));
            h.set_lock_reading(reading);
            h.reconcile_lock(&[]);
            assert!(!h.restore.lock().unwrap().pending());
            h.set_lock_reading(Reading::Unlocked);
            h.reconcile_lock(&[]);
            assert!(!h.waiting_for_unlock_catalog());
            assert_eq!(h.desired.lock().unwrap().source, StreamSource::None {});
        }
    }
    #[test]
    fn upkeep_keeps_epoch_and_initial_apps_until_the_fresh_catalog_barrier_opens() {
        let (_dir, h) = host();
        h.publish("apps", Message::new(kind::APP_LIST, b"[]".to_vec()));
        let mut initial = h.initial_state(false);
        let mut epoch = h.catalog_revision.load(Ordering::Acquire);
        let before = initial.clone();
        let old_epoch = epoch;
        h.set_lock_reading(Reading::ScreenLocked);
        assert!(h.upkeep_initial(&mut epoch, &mut initial, false).is_none());
        assert_eq!(epoch, old_epoch);
        assert_eq!(initial, before);
        h.set_lock_reading(Reading::Unlocked);
        assert!(h.waiting_for_unlock_catalog());
        assert!(h.upkeep_initial(&mut epoch, &mut initial, false).is_none());
        assert_eq!(epoch, old_epoch);
        assert_eq!(initial, before);
        // No changed app payload/event is needed to resend after unlocking.
        h.publish("apps", Message::new(kind::APP_LIST, b"[]".to_vec()));
        h.reconcile_lock(&[]);
        let (changed, messages) = h.upkeep_initial(&mut epoch, &mut initial, false).unwrap();
        assert!(changed);
        assert_eq!(epoch, h.catalog_revision.load(Ordering::Acquire));
        assert!(initial.is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(
            h.outgoing(messages[0].clone()).unwrap().kind,
            kind::APP_LIST
        );
        let (changed, messages) = h.upkeep_initial(&mut epoch, &mut initial, false).unwrap();
        assert!(!changed);
        assert!(messages.is_empty());
    }
    #[test]
    fn refused_selects_do_not_change_restore_or_restart_even_after_unlock() {
        for handled in [
            Reading::ScreenLocked,
            Reading::OffConsole,
            Reading::Unlocked,
        ] {
            let (_dir, h) = host();
            h.sinks
                .lock()
                .unwrap()
                .insert(1, Arc::new(VideoSink::default()));
            h.select(StreamSource::Window { id: 7 });
            h.set_lock_reading(Reading::ScreenLocked);
            h.reconcile_lock(&[]);
            h.set_lock_reading(handled);
            let before = h.desired.lock().unwrap().clone();
            let revision = h.restore.lock().unwrap().revision();
            let pending = *h.unlock_pending.lock().unwrap();
            h.try_select_at(StreamSource::Window { id: 42 }, Reading::ScreenLocked)
                .unwrap();
            assert_eq!(*h.desired.lock().unwrap(), before);
            assert_eq!(h.restore.lock().unwrap().revision(), revision);
            assert_eq!(*h.unlock_pending.lock().unwrap(), pending);
            h.set_lock_reading(Reading::Unlocked);
            h.reconcile_lock(&[7, 42]);
            assert_eq!(
                h.desired.lock().unwrap().source,
                StreamSource::Window { id: 7 }
            );
        }
    }
    #[test]
    fn uac_picks_preserve_source_and_explicit_none_survives_lock_reconciliation() {
        let (_dir, h) = host();
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        h.select(StreamSource::Window { id: 7 });
        h.set_lock_reading(Reading::SecureDesktop);
        let before = h.desired.lock().unwrap().clone();
        for source in [
            StreamSource::Desktop {},
            StreamSource::None {},
            StreamSource::Window { id: 9 },
        ] {
            h.try_select_at(source, Reading::Unlocked).unwrap();
            assert_eq!(*h.desired.lock().unwrap(), before);
        }
        h.set_lock_reading(Reading::ScreenLocked);
        h.reconcile_lock(&[]);
        h.select(StreamSource::None {});
        h.reconcile_lock(&[]);
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::None {});
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[7]);
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::None {});
    }
    #[test]
    fn unlock_catalog_barrier_hides_stale_lists_and_rejects_old_epoch_reads() {
        let (_dir, h) = host();
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        h.catalog.send_replace(vec![window(7)]);
        h.select(StreamSource::Window { id: 7 });
        let stale = h.catalog_message().unwrap();
        let old = h.lock_snapshot();
        h.set_lock_reading(Reading::ScreenLocked);
        h.reconcile_lock(&[]);
        h.set_lock_reading(Reading::Unlocked);
        assert!(h.waiting_for_unlock_catalog());
        let direct: WindowList =
            serde_json::from_slice(&h.catalog_message().unwrap().payload).unwrap();
        assert!(direct.windows.is_empty());
        assert!(h.outgoing(stale).is_none());
        h.reconcile_lock_at(&[7], old);
        assert!(h.waiting_for_unlock_catalog());
        h.reconcile_lock(&[7]);
        assert!(!h.waiting_for_unlock_catalog());
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 7 }
        );
        let list: WindowList =
            serde_json::from_slice(&h.catalog_message().unwrap().payload).unwrap();
        assert_eq!(list.locked, None);
        assert_eq!(list.windows.len(), 1);
    }
    #[test]
    fn relock_during_catalog_wait_sends_the_new_locked_list() {
        let (_dir, h) = host();
        h.set_lock_reading(Reading::ScreenLocked);
        h.set_lock_reading(Reading::Unlocked);
        assert!(h.waiting_for_unlock_catalog());
        h.set_lock_reading(Reading::OffConsole);
        let message = h.outgoing(h.catalog_message().unwrap()).unwrap();
        let list: WindowList = serde_json::from_slice(&message.payload).unwrap();
        assert_eq!(list.locked, Some(true));
        assert_eq!(list.off_console, Some(true));
    }
    #[test]
    fn unlocked_list_is_byte_identical_and_secure_desktop_does_not_lock_list() {
        let (_dir, h) = host();
        let before = h.catalog_message().unwrap();
        assert_eq!(
            String::from_utf8(before.payload.clone()).unwrap(),
            format!(
                r#"{{"macName":"my-pc","windows":[],"active":{{"none":{{}}}},"protocol":1,"hostVersion":"{}","clipboard":1,"desktopDisplays":1,"desktopDisplay":1,"desktopDisplayNames":[]}}"#,
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(h.outgoing(before.clone()).unwrap(), before);
        h.set_lock_reading(Reading::SecureDesktop);
        assert_eq!(h.catalog_message().unwrap().payload, before.payload);
        for reading in [Reading::ScreenLocked, Reading::OffConsole] {
            h.set_lock_reading(reading);
            let list = h.outgoing(before.clone()).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&list.payload).unwrap();
            assert_eq!(value["locked"], true);
            assert_eq!(value["windows"], serde_json::json!([]));
            assert_eq!(
                value.get("offConsole").is_some(),
                reading == Reading::OffConsole
            );
            for key in [
                "clipboard",
                "desktopDisplays",
                "desktopDisplay",
                "desktopDisplayNames",
                "offConsoleView",
            ] {
                assert!(value.get(key).is_none());
            }
        }
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[]); // first fresh post-unlock catalog
        assert_eq!(h.catalog_message().unwrap().payload, before.payload);
    }
    #[test]
    fn coalesced_lock_unlock_restores_and_a_newer_pick_wins() {
        let (_dir, h) = host();
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        h.catalog.send_replace(vec![window(1), window(2)]);
        h.select(StreamSource::Window { id: 1 });
        let first = h.desired.lock().unwrap().generation;
        h.set_lock_reading(Reading::ScreenLocked);
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[1, 2]);
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 1 }
        );
        assert!(h.desired.lock().unwrap().generation > first);
        h.set_lock_reading(Reading::ScreenLocked);
        h.reconcile_lock(&[]);
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::Desktop {});
        h.set_lock_reading(Reading::Unlocked);
        h.select(StreamSource::Window { id: 2 });
        h.reconcile_lock(&[1, 2]);
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 2 }
        );
        h.set_lock_reading(Reading::SecureDesktop);
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[1, 2]);
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 2 }
        );
        h.set_lock_reading(Reading::ScreenLocked);
        h.reconcile_lock(&[]);
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[]);
        assert_eq!(h.desired.lock().unwrap().source, StreamSource::Desktop {});
    }
    #[tokio::test]
    async fn final_writer_drops_queued_private_data_and_sanitizes_old_lists_and_menus() {
        for reading in [Reading::ScreenLocked, Reading::OffConsole] {
            let (_dir, h) = host();
            h.catalog.send_replace(vec![window(1)]);
            h.select(StreamSource::Window { id: 1 });
            let old_list = h.catalog_message().unwrap();
            let old_gate = h.lock_snapshot();
            h.set_lock_reading(reading);
            let gate = h.lock_snapshot();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let (_media_tx, media_rx) = tokio::sync::mpsc::channel(4);
            for k in [
                kind::THUMBNAIL,
                kind::APP_ICON,
                kind::APP_LIST,
                kind::CURSOR_SHAPE,
                kind::MAC_POINTER,
                kind::CLIPBOARD,
                kind::AUDIO,
                kind::TEXT_FOCUS,
            ] {
                tx.send(Message::new(k, b"private".to_vec())).await.unwrap();
            }
            tx.send(old_list).await.unwrap();
            tx.send(Message::json(kind::MAC_MENU,&serde_json::json!({"version":99,"appName":"private","menus":[{"title":"private"}],"answering":17})).unwrap()).await.unwrap();
            for picture in [Picture::Source, Picture::Secure, Picture::Placeholder] {
                for epoch in [old_gate.epoch, gate.epoch] {
                    let mut m = Message::new(kind::FRAME, vec![picture as u8]);
                    m.keyframe = true;
                    m.video = Some(lock_policy::VideoTag { picture, epoch });
                    tx.send(m).await.unwrap();
                }
            }
            tx.send(Message::new(kind::PONG, vec![7])).await.unwrap();
            tx.send(goodbye_message(false).unwrap()).await.unwrap();
            let (server, mut client) = tokio::io::duplex(65536);
            let task = tokio::spawn(write_messages(
                server,
                rx,
                media_rx,
                Arc::new(VideoSink::default()),
                h,
                1,
            ));
            let mut frames = vec![];
            loop {
                let m = Message::read(&mut client, wire::CLIENT_CAP).await.unwrap();
                match m.kind {
                    kind::WINDOW_LIST => {
                        let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
                        assert_eq!(v["locked"], true);
                        assert_eq!(v["windows"], serde_json::json!([]));
                    }
                    kind::MAC_MENU => {
                        let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
                        assert_eq!(v["note"], "The PC is locked.");
                        assert_eq!(v["answering"], 17);
                        assert!(!String::from_utf8_lossy(&m.payload).contains("private"));
                    }
                    kind::FRAME => frames.push(m.payload[0]),
                    kind::PONG => assert_eq!(m.payload, vec![7]),
                    kind::GOODBYE => break,
                    _ => panic!("private kind {} escaped gate", m.kind),
                }
            }
            assert_eq!(
                frames,
                if reading == Reading::ScreenLocked {
                    vec![Picture::Secure as u8, Picture::Placeholder as u8]
                } else {
                    vec![Picture::Placeholder as u8]
                }
            );
            task.await.unwrap().unwrap();
        }
    }
    #[test]
    fn settings_and_display_restarts_preserve_the_window_remembered_at_lock() {
        let (_dir, h) = host();
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        h.select(StreamSource::Window { id: 1 });
        h.set_lock_reading(Reading::ScreenLocked);
        h.reconcile_lock(&[]);
        h.apply_settings(
            &serde_json::from_value(serde_json::json!({"token":1,"virtualDisplay":true})).unwrap(),
        );
        h.restart(StreamSource::Desktop {}).unwrap(); // display topology refresh
        h.set_lock_reading(Reading::Unlocked);
        h.reconcile_lock(&[1]);
        assert_eq!(
            h.desired.lock().unwrap().source,
            StreamSource::Window { id: 1 }
        );
    }
    #[test]
    fn concurrent_unlock_restore_never_overwrites_a_new_pick() {
        let (_dir, h) = host();
        h.sinks
            .lock()
            .unwrap()
            .insert(1, Arc::new(VideoSink::default()));
        for _ in 0..64 {
            h.select(StreamSource::Window { id: 1 });
            h.set_lock_reading(Reading::ScreenLocked);
            h.reconcile_lock(&[]);
            h.set_lock_reading(Reading::Unlocked);
            std::thread::scope(|s| {
                let barrier = Arc::new(std::sync::Barrier::new(2));
                let other = barrier.clone();
                let h = &h;
                s.spawn(move || {
                    other.wait();
                    h.reconcile_lock(&[1, 2]);
                });
                barrier.wait();
                h.select(StreamSource::Window { id: 2 });
            });
            assert_eq!(
                h.desired.lock().unwrap().source,
                StreamSource::Window { id: 2 }
            );
        }
    }
    #[test]
    fn old_picture_cannot_escape_after_a_complete_lock_cycle() {
        let (_dir, h) = host();
        let old = h.lock_snapshot();
        let mut m = Message::new(kind::FRAME, vec![1]);
        m.video = Some(lock_policy::VideoTag {
            picture: Picture::Source,
            epoch: old.epoch,
        });
        assert!(h.outgoing(m.clone()).is_some());
        h.set_lock_reading(Reading::ScreenLocked);
        h.set_lock_reading(Reading::Unlocked);
        assert!(h.outgoing(m).is_none());
    }
}
