use crate::{
    input_policy::{
        KeyMode, PlacementIntent, allowed_without_source, disposable_motion, held_modifier,
        hid_for_mode, is_modifier, modifier_keys, scroll_delta, should_focus,
    },
    payloads::{InputEvent, PointerAction, ScrollPhase, StreamSource, Viewport},
    sizer,
};
use anyhow::{Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use windows::Win32::{
    Foundation::*,
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
#[derive(Default)]
pub struct Injector {
    key_mode: KeyMode,
    keys: BTreeMap<u16, u16>,
    pending_release: BTreeSet<u16>,
    left: bool,
    right: bool,
    scroll_x: f64,
    scroll_y: f64,
}
thread_local! {static GATE:std::cell::RefCell<Option<(std::sync::Weak<crate::session::Host>,crate::lock_policy::Snapshot)>>=const{std::cell::RefCell::new(None)};}
fn check_gate(inputs: &[INPUT]) -> Result<()> {
    let ups_only = inputs.iter().all(|i| unsafe {
        match i.r#type {
            INPUT_KEYBOARD => i.Anonymous.ki.dwFlags & KEYEVENTF_KEYUP != KEYBD_EVENT_FLAGS(0),
            INPUT_MOUSE => matches!(
                i.Anonymous.mi.dwFlags,
                MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP
            ),
            _ => false,
        }
    });
    if !ups_only {
        GATE.with(|s| {
            if let Some((h, g)) = s.borrow().as_ref() {
                ensure!(
                    h.upgrade()
                        .is_some_and(|h| h.lock_snapshot() == *g && !g.reading.protected()),
                    "PC locked during input"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}
fn send_batch(inputs: &[INPUT]) -> Result<()> {
    #[cfg(test)]
    tests::SUBMITTED_INPUTS.with(|count| count.set(count.get() + inputs.len()));
    let mut progress = crate::input_policy::SubmissionProgress::default();
    crate::input_policy::submit_in_order(inputs, |remaining| {
        let chunk = &remaining[..remaining.len().min(512)];
        check_gate(chunk)?;
        let sent = unsafe { SendInput(chunk, std::mem::size_of::<INPUT>() as i32) } as usize;
        progress.record(
            sent,
            std::time::Instant::now(),
            std::time::Duration::from_secs(2),
        )?;
        if sent == 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(sent)
    })
}
fn send(input: INPUT) -> Result<()> {
    send_batch(&[input])
}
fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: i32) -> Result<()> {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    })
}
fn key_input(vk: u16, down: bool) -> INPUT {
    unsafe {
        let scan = MapVirtualKeyW((vk & 0xff) as u32, MAPVK_VK_TO_VSC_EX);
        let mut flags = if down {
            KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        if scan & 0xff00 != 0 || vk & 0x100 != 0 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(if scan == 0 { vk & 0xff } else { 0 }),
                    wScan: scan as u16 & 0xff,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }
}
fn key(vk: u16, down: bool) -> Result<()> {
    send(key_input(vk, down))
}
fn unicode_input(unit: u16, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE
                    | if down {
                        KEYBD_EVENT_FLAGS(0)
                    } else {
                        KEYEVENTF_KEYUP
                    },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
fn focus(source: StreamSource, allow_attach: bool) -> Result<()> {
    let StreamSource::Window { id } = source else {
        return Ok(());
    };
    unsafe {
        let window = sizer::hwnd(id);
        let foreground = GetForegroundWindow();
        if related_foreground(window, foreground) {
            return Ok(());
        }
        let _ = SetForegroundWindow(window);
        if allow_attach && !related_foreground(window, GetForegroundWindow()) {
            let foreground = GetForegroundWindow();
            let ours = GetCurrentThreadId();
            let theirs = GetWindowThreadProcessId(foreground, None);
            let attached =
                theirs != 0 && theirs != ours && AttachThreadInput(ours, theirs, true).as_bool();
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = BringWindowToTop(window);
            let _ = SetForegroundWindow(window);
            if attached {
                let _ = AttachThreadInput(ours, theirs, false);
            }
        }
        ensure!(
            related_foreground(window, GetForegroundWindow()),
            "could not focus streamed window"
        );
    }
    Ok(())
}
fn related_foreground(window: HWND, foreground: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(window)).as_bool() || !IsWindow(Some(foreground)).as_bool() {
            return false;
        }
        let root = GetAncestor(window, GA_ROOTOWNER);
        if window == foreground
            || (!root.0.is_null() && root == GetAncestor(foreground, GA_ROOTOWNER))
        {
            return true;
        }
        let mut target_pid = 0;
        let mut foreground_pid = 0;
        GetWindowThreadProcessId(window, Some(&mut target_pid));
        GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
        target_pid != 0
            && target_pid == foreground_pid
            && !crate::catalog::is_app_window(foreground)
    }
}
impl Injector {
    fn move_to(&self, r: RECT, x: f64, y: f64) -> Result<()> {
        ensure!(
            r.right > r.left && r.bottom > r.top,
            "empty capture rectangle"
        );
        let finite = |v: f64| if v.is_finite() { v.clamp(0., 1.) } else { 0. };
        let px = (r.left as f64 + finite(x) * (r.right - r.left) as f64).round() as i32;
        let py = (r.top as f64 + finite(y) * (r.bottom - r.top) as f64).round() as i32;
        unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let x = (px.clamp(r.left, r.right - 1) - left) as i64 * 65535 / (width - 1) as i64;
            let y = (py.clamp(r.top, r.bottom - 1) - top) as i64 * 65535 / (height - 1) as i64;
            mouse(
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                x as i32,
                y as i32,
                0,
            )
        }
    }
    pub fn apply(&mut self, source: StreamSource, event: &InputEvent) -> Result<()> {
        if let InputEvent::Key {
            hid_usage,
            down: false,
            ..
        } = event
            && !self.keys.contains_key(hid_usage)
        {
            return Ok(());
        }
        if matches!(source, StreamSource::None {}) {
            if !allowed_without_source(event) {
                return Ok(());
            }
            // A release without a source may clear only state owned by this session.
            match event {
                InputEvent::Pointer {
                    action: PointerAction::LeftUp,
                    ..
                } if !self.left => return Ok(()),
                InputEvent::Pointer {
                    action: PointerAction::RightUp,
                    ..
                } if !self.right => return Ok(()),
                InputEvent::Key { hid_usage, .. } if !self.keys.contains_key(hid_usage) => {
                    return Ok(());
                }
                _ => {}
            }
        }
        if should_focus(event)
            && let Err(error) = focus(source, false)
        {
            // Attachment can reset keyboard state; recover only between held-key sequences.
            if self.keys.is_empty() && self.pending_release.is_empty() {
                focus(source, true)?;
            } else {
                return Err(error);
            }
        }
        match event {
            InputEvent::Pointer { action, x, y } => {
                let position = if matches!(source, StreamSource::None {}) {
                    Ok(())
                } else {
                    sizer::source_rect(source).and_then(|r| self.move_to(r, *x, *y))
                };
                // Releases must reach SendInput even if the target vanished or focus changed.
                if matches!(action, PointerAction::LeftUp | PointerAction::RightUp) {
                    if let Err(e) = position {
                        tracing::debug!("release position: {e:#}");
                    }
                } else {
                    position?;
                }
                let flags = match action {
                    PointerAction::Move => return Ok(()),
                    PointerAction::LeftDown => MOUSEEVENTF_LEFTDOWN,
                    PointerAction::LeftUp => MOUSEEVENTF_LEFTUP,
                    PointerAction::RightDown => MOUSEEVENTF_RIGHTDOWN,
                    PointerAction::RightUp => MOUSEEVENTF_RIGHTUP,
                };
                mouse(flags, 0, 0, 0)?;
                match action {
                    PointerAction::LeftDown => self.left = true,
                    PointerAction::LeftUp => self.left = false,
                    PointerAction::RightDown => self.right = true,
                    PointerAction::RightUp => self.right = false,
                    PointerAction::Move => {}
                }
            }
            InputEvent::Scroll { x, y, dx, dy } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Ok(());
                }
                let r = sizer::source_rect(source)?;
                self.move_to(r, *x, *y)?;
                let x = scroll_delta(&mut self.scroll_x, -*dx, r.right - r.left);
                let y = scroll_delta(&mut self.scroll_y, *dy, r.bottom - r.top);
                if x != 0 {
                    mouse(MOUSEEVENTF_HWHEEL, 0, 0, x)?;
                }
                if y != 0 {
                    mouse(MOUSEEVENTF_WHEEL, 0, 0, y)?;
                }
            }
            InputEvent::ScrollGesture {
                phase: ScrollPhase::Began,
                ..
            } => {
                self.scroll_x = 0.;
                self.scroll_y = 0.;
            }
            InputEvent::ScrollGesture { .. } => {}
            InputEvent::Text { text } => {
                tracing::debug!(units = text.encode_utf16().count(), "text event");
                let mods: BTreeSet<u16> = self
                    .keys
                    .values()
                    .copied()
                    .chain(self.pending_release.iter().copied())
                    .filter(|v| is_modifier(*v))
                    .collect();
                for v in mods {
                    key(v, false)?;
                    self.keys.retain(|_, held| *held != v);
                    self.pending_release.remove(&v);
                }
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                // Bounded chunks preserve down/up order; retry only each unsent suffix.
                let mut inputs = Vec::with_capacity(512);
                for unit in normalized.encode_utf16() {
                    let make = |down| match unit {
                        8..=10 => key_input(if unit == 10 { 13 } else { unit }, down),
                        _ => unicode_input(unit, down),
                    };
                    inputs.extend([make(true), make(false)]);
                    if inputs.len() == 512 {
                        send_batch(&inputs)?;
                        inputs.clear();
                    }
                }
                send_batch(&inputs)?;
            }
            InputEvent::Key {
                hid_usage,
                down,
                modifiers,
            } => {
                tracing::debug!(down, "key event");
                let Some(vk) = hid_for_mode(*hid_usage, self.key_mode) else {
                    return Ok(());
                };
                let mut temporary = vec![];
                let result = (|| -> Result<()> {
                    if *down && !is_modifier(vk) {
                        for (bit, m) in modifier_keys(self.key_mode) {
                            if modifiers & (1 << bit) != 0
                                && !held_modifier(&self.keys, m)
                                && !temporary.contains(&m)
                            {
                                key(m, true)?;
                                self.pending_release.insert(m);
                                temporary.push(m);
                            }
                        }
                    }
                    let another_owner = self
                        .keys
                        .iter()
                        .any(|(usage, held)| usage != hid_usage && *held == vk);
                    if !another_owner || (*down && !is_modifier(vk)) {
                        key(vk, *down)?;
                    }
                    if *down {
                        self.keys.insert(*hid_usage, vk);
                    } else {
                        self.keys.remove(hid_usage);
                    }
                    Ok(())
                })();
                let mut cleanup = Ok(());
                for m in temporary.into_iter().rev() {
                    match key(m, false) {
                        Ok(()) => {
                            self.pending_release.remove(&m);
                        }
                        Err(e) => cleanup = Err(e),
                    }
                }
                result?;
                cleanup?;
            }
        }
        Ok(())
    }
    pub fn release_all(&mut self) {
        let mut keys: Vec<_> = std::mem::take(&mut self.keys)
            .into_values()
            .chain(std::mem::take(&mut self.pending_release))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        keys.sort_by_key(|v| is_modifier(*v));
        for k in keys {
            let _ = key(k, false);
        }
        if self.left {
            let _ = mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
        }
        if self.right {
            let _ = mouse(MOUSEEVENTF_RIGHTUP, 0, 0, 0);
        }
        self.left = false;
        self.right = false;
    }
}
impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! {
        pub(super) static SUBMITTED_INPUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    #[test]
    fn stray_key_ups_do_not_submit_native_input() {
        let mut injector = Injector::default();
        let before = SUBMITTED_INPUTS.with(|count| count.get());
        for source in [
            StreamSource::None {},
            StreamSource::Desktop {},
            StreamSource::Window { id: 0 },
        ] {
            for hid_usage in [0xe0, 0xe2, 0x4c] {
                injector
                    .apply(
                        source,
                        &InputEvent::Key {
                            hid_usage,
                            down: false,
                            modifiers: 0,
                        },
                    )
                    .unwrap();
            }
        }
        assert!(injector.keys.is_empty());
        assert_eq!(SUBMITTED_INPUTS.with(|count| count.get()), before);
    }
}

fn reset_epoch<C>(
    previous: &mut u64,
    current: u64,
    injectors: &mut BTreeMap<usize, (Injector, C)>,
    cad: &mut BTreeMap<usize, (crate::input_policy::CadChord, C)>,
) {
    crate::input_policy::reset_input_epoch(previous, current, || {
        for (injector, _) in injectors.values_mut() {
            injector.release_all();
        }
        for (chord, _) in cad.values_mut() {
            chord.reset_modifiers();
        }
    });
}

enum Command {
    VirtualFailed {
        generation: u64,
        note: String,
    },
    Event {
        session: usize,
        source: StreamSource,
        event: InputEvent,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        arrived: crate::lock_policy::Snapshot,
        paired: bool,
        key_mode: KeyMode,
    },
    Fit {
        source: StreamSource,
        viewport: Option<Viewport>,
        intent: PlacementIntent,
        arrived: crate::lock_policy::Snapshot,
        virtual_display: bool,
        reset_stage: bool,
        fps: u32,
        generation: u64,
    },
}

/// Placement, activation and injection share one FIFO and one native thread for the host.
/// Encoder restarts never touch focus or window placement.
pub struct InputThread {
    sender: crate::input_policy::InputSender<Command>,
    host: std::sync::Weak<crate::session::Host>,
    pub failed: tokio::sync::watch::Receiver<bool>,
    ready: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // Session cancellation never needs a slot in the saturated data queue.
    sessions: std::sync::Mutex<BTreeMap<usize, std::sync::Arc<std::sync::atomic::AtomicBool>>>,
}
struct FailureGuard(tokio::sync::watch::Sender<bool>);
impl Drop for FailureGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.send_replace(true);
        }
    }
}
struct StoppedGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for StoppedGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}
impl InputThread {
    pub fn new(
        host: std::sync::Arc<crate::session::Host>,
    ) -> Result<(Self, std::thread::JoinHandle<()>)> {
        let (sender, receiver) = crate::input_policy::input_channel(128, 4 * 1024 * 1024);
        let (failure, failed) = tokio::sync::watch::channel(false);
        let ready = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let completed = ready.clone();
        let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = stopped.clone();
        let weak_host = std::sync::Arc::downgrade(&host);
        let worker = std::thread::Builder::new()
            .name("sill-input".into())
            .spawn(move || {
                use std::sync::{
                    Arc,
                    atomic::{AtomicBool, Ordering},
                };
                let _stopped = StoppedGuard(finished);
                let _failure = FailureGuard(failure.clone());
                // Construct/drop the runtime on this native thread, including
                // spawn/init failure paths. Sizer drops before Stage on unwind.
                let mut stage = match crate::virtual_stage::Stage::new(host.clone()) {
                    Ok(stage) => stage,
                    Err(e) => {
                        tracing::error!("virtual stage initialization: {e:#}");
                        failure.send_replace(true);
                        return;
                    }
                };
                // AttachThreadInput on source selection requires this thread's message queue.
                unsafe {
                    let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
                }
                let mut injectors = BTreeMap::<usize, (Injector, Arc<AtomicBool>)>::new();
                let mut cad =
                    BTreeMap::<usize, (crate::input_policy::CadChord, Arc<AtomicBool>)>::new();
                let mut sizer = sizer::Sizer::default();
                let mut lock_epoch = host.lock_snapshot().epoch;
                loop {
                    let gate = host.lock_snapshot();
                    reset_epoch(&mut lock_epoch, gate.epoch, &mut injectors, &mut cad);
                    // Drop cancelled injectors even when no more commands arrive. The session
                    // admission map and data queue are both bounded independently.
                    stage.poll(&mut sizer);
                    injectors.retain(|_, (_, cancelled)| !cancelled.load(Ordering::Acquire));
                    cad.retain(|_, (_, cancelled)| !cancelled.load(Ordering::Acquire));
                    let input = match receiver.recv_timeout(std::time::Duration::from_millis(25)) {
                        Ok(Some(input)) => input,
                        Ok(None) => break,
                        Err(_) => continue,
                    };
                    match input {
                        Command::VirtualFailed { generation, note } => {
                            stage.capture_failed(&mut sizer, generation, note)
                        }
                        Command::Event {
                            session,
                            source,
                            event,
                            cancelled,
                            arrived,
                            paired,
                            key_mode,
                        } => {
                            let gate = host.lock_snapshot();
                            reset_epoch(&mut lock_epoch, gate.epoch, &mut injectors, &mut cad);
                            if cancelled.load(Ordering::Acquire) {
                                continue;
                            }
                            let (chord, _) = cad.entry(session).or_insert_with(|| {
                                (crate::input_policy::CadChord::default(), cancelled.clone())
                            });
                            if arrived.epoch != gate.epoch {
                                if matches!(event, InputEvent::Key { down: false, .. }) {
                                    chord.filter(&event, false);
                                }
                                continue;
                            }
                            let authorized = paired
                                && host.session_paired(session)
                                && gate.reading != crate::lock_policy::Reading::OffConsole;
                            match chord.filter(&event, authorized) {
                                crate::input_policy::CadAction::Request => {
                                    if !gate.reading.protected()
                                        && let Some((injector, _)) = injectors.get_mut(&session)
                                    {
                                        injector.release_all();
                                    }
                                    host.secure.sas(session, gate);
                                    continue;
                                }
                                crate::input_policy::CadAction::Swallow => continue,
                                crate::input_policy::CadAction::Pass => {}
                            }
                            if gate.reading.protected() {
                                if paired
                                    && host.session_paired(session)
                                    && crate::lock_policy::allowed(gate.reading).secure_picture
                                {
                                    host.secure.input(session, event, gate, key_mode);
                                }
                                continue;
                            }
                            if cancelled.load(Ordering::Acquire)
                                || host.desired.lock().unwrap().source != source
                            {
                                continue;
                            }
                            let (injector, _) = injectors.entry(session).or_insert_with(|| {
                                let mut injector = Injector::default();
                                injector.key_mode = key_mode;
                                (injector, cancelled)
                            });
                            GATE.with(|s| *s.borrow_mut() = Some((Arc::downgrade(&host), gate)));
                            if let Err(e) = injector.apply(source, &event) {
                                if disposable_motion(&event) {
                                    tracing::debug!("pointer position: {e:#}");
                                } else {
                                    tracing::warn!(session, "input event skipped: {e:#}");
                                    injector.release_all();
                                }
                            }
                        }
                        Command::Fit {
                            source,
                            viewport,
                            intent,
                            arrived,
                            virtual_display,
                            reset_stage,
                            fps,
                            generation,
                        } => {
                            if arrived != host.lock_snapshot()
                                || generation != host.desired.lock().unwrap().generation
                            {
                                continue;
                            }
                            if host.lock_snapshot().reading.protected() {
                                stage.reset(&mut sizer);
                                sizer.restore();
                                completed.store(generation, Ordering::Release);
                                continue;
                            }
                            if intent.restores() {
                                for (injector, _) in injectors.values_mut() {
                                    injector.release_all();
                                }
                            }
                            if reset_stage {
                                stage.reset(&mut sizer);
                            }
                            stage.fit(
                                &mut sizer,
                                source,
                                viewport.as_ref(),
                                intent,
                                virtual_display,
                                fps,
                            );
                            completed.store(generation, Ordering::Release);
                            if intent.activates()
                                && arrived == host.lock_snapshot()
                                && !host.lock_snapshot().reading.protected()
                                && let Err(e) = focus(source, true)
                            {
                                tracing::warn!("source focus: {e:#}");
                            }
                        }
                    }
                }
                // Release keys before restoring placement; both happen on this thread.
                drop(injectors);
                stage.stop(&mut sizer);
                sizer.restore();
            })?;
        Ok((
            Self {
                sender,
                host: weak_host,
                failed,
                ready,
                stopped,
                sessions: std::sync::Mutex::new(BTreeMap::new()),
            },
            worker,
        ))
    }
    pub fn apply(
        &self,
        session: usize,
        source: StreamSource,
        event: InputEvent,
        arrived: crate::lock_policy::Snapshot,
        paired: bool,
        key_mode: KeyMode,
    ) -> Result<()> {
        let cancelled = {
            let mut sessions = self.sessions.lock().unwrap();
            ensure!(
                sessions.contains_key(&session) || sessions.len() < 128,
                "input session capacity exceeded"
            );
            sessions.entry(session).or_default().clone()
        };
        let coalesce = crate::input_policy::event_coalesce(session, source, &event);
        let bytes = std::mem::size_of::<Command>()
            + match &event {
                InputEvent::Text { text } => text.capacity(),
                _ => 0,
            };
        self.sender.send(
            Command::Event {
                session,
                source,
                event,
                cancelled,
                arrived,
                paired,
                key_mode,
            },
            coalesce,
            bytes,
        )?;
        Ok(())
    }
    pub fn virtual_failed(&self, generation: u64, note: String) {
        let note: String = note.chars().take(1024).collect();
        if let Err(e) = self.sender.send_latest(
            1,
            Command::VirtualFailed { generation, note },
            |old, new| match (&old, &new) {
                (
                    Command::VirtualFailed { generation: a, .. },
                    Command::VirtualFailed { generation: b, .. },
                ) if a > b => old,
                _ => new,
            },
        ) {
            tracing::warn!("virtual display failure queue: {e}");
        }
    }
    pub fn ready(&self, generation: u64) -> bool {
        self.ready.load(std::sync::atomic::Ordering::Acquire) == generation
    }
    fn gate_snapshot(&self) -> crate::lock_policy::Snapshot {
        self.host
            .upgrade()
            .map(|h| h.lock_snapshot())
            .unwrap_or(crate::lock_policy::Snapshot {
                reading: crate::lock_policy::Reading::OffConsole,
                epoch: u64::MAX,
            })
    }
    pub fn fit(
        &self,
        source: StreamSource,
        viewport: Option<Viewport>,
        intent: PlacementIntent,
        virtual_display: bool,
        fps: u32,
        generation: u64,
    ) -> Result<()> {
        self.sender.send_latest(
            0,
            Command::Fit {
                source,
                viewport,
                intent,
                arrived: self.gate_snapshot(),
                virtual_display,
                reset_stage: false,
                fps,
                generation,
            },
            |old, mut new| {
                if let (
                    Command::Fit {
                        intent: previous,
                        arrived: old_gate,
                        virtual_display: old_virtual,
                        reset_stage: old_reset,
                        ..
                    },
                    Command::Fit {
                        intent,
                        arrived,
                        virtual_display,
                        reset_stage,
                        ..
                    },
                ) = (old, &mut new)
                {
                    if old_gate == *arrived {
                        *intent = (*intent).max(previous);
                    }
                    // Preserve an off/on edge even if only the latest desired
                    // state is delivered, including retry after a failed window.
                    *reset_stage |= old_reset || old_virtual != *virtual_display;
                }
                new
            },
        )?;
        Ok(())
    }
    pub fn release(&self, session: usize) {
        if let Some(cancelled) = self.sessions.lock().unwrap().remove(&session) {
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn stop(&self) {
        self.sender.close();
    }
}
