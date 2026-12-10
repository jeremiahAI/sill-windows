pub use crate::payloads::KeyMode;
use crate::payloads::{InputEvent, PointerAction, StreamSource};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CadAction {
    Pass,
    Swallow,
    Request,
}
/// Track physical usages before either key-mode translation. In particular GUI/Command
/// is never Control, even when normal Alias-mode injection maps it to Control.
#[derive(Default)]
pub struct CadChord {
    held: std::collections::BTreeSet<u16>,
    delete: DeleteState,
}
#[derive(Default)]
enum DeleteState {
    #[default]
    Up,
    Passed,
    Swallowed,
}
impl CadChord {
    pub fn filter(&mut self, event: &InputEvent, paired: bool) -> CadAction {
        let InputEvent::Key {
            hid_usage,
            down,
            modifiers,
        } = event
        else {
            if matches!(event, InputEvent::Text { .. }) {
                self.held.clear();
            }
            return CadAction::Pass;
        };
        if matches!(hid_usage, 0xe0 | 0xe4 | 0xe2 | 0xe6) {
            if *down {
                self.held.insert(*hid_usage);
            } else {
                self.held.remove(hid_usage);
            }
        }
        if *hid_usage != 0x4c {
            return CadAction::Pass;
        }
        match self.delete {
            DeleteState::Passed => {
                if !down {
                    self.delete = DeleteState::Up;
                }
                return CadAction::Pass;
            }
            DeleteState::Swallowed => {
                if !down {
                    self.delete = DeleteState::Up;
                }
                return CadAction::Swallow;
            }
            DeleteState::Up => {}
        }
        let control =
            modifiers & (1 << 18) != 0 || self.held.iter().any(|u| matches!(u, 0xe0 | 0xe4));
        let alt = modifiers & (1 << 19) != 0 || self.held.iter().any(|u| matches!(u, 0xe2 | 0xe6));
        if paired && *down && control && alt {
            self.delete = DeleteState::Swallowed;
            CadAction::Request
        } else {
            if *down {
                self.delete = DeleteState::Passed;
            }
            CadAction::Pass
        }
    }
    /// Desktop changes release injected modifiers, but the consumed Delete still
    /// owns its eventual key-up on the new desktop.
    pub fn reset_modifiers(&mut self) {
        self.held.clear();
        if matches!(self.delete, DeleteState::Passed) {
            self.delete = DeleteState::Up;
        }
    }
}

/// Check both before waiting and after receiving an event, before filtering it.
/// Advancing once keeps the next loop from releasing a new epoch's first key.
pub fn reset_input_epoch(previous: &mut u64, current: u64, reset: impl FnOnce()) {
    if *previous != current {
        *previous = current;
        reset();
    }
}

/// Only identical adjacent classes may replace one another. None is an ordering barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coalesce {
    Move {
        session: usize,
        source: StreamSource,
    },
    Fit {
        source: StreamSource,
    },
}
pub fn event_coalesce(
    session: usize,
    source: StreamSource,
    event: &InputEvent,
) -> Option<Coalesce> {
    disposable_motion(event).then_some(Coalesce::Move { session, source })
}
pub fn fit_coalesce(source: StreamSource, selecting: bool) -> Option<Coalesce> {
    (!selecting).then_some(Coalesce::Fit { source })
}
struct QueuedInput<T> {
    value: T,
    coalesce: Option<Coalesce>,
    bytes: usize,
}
struct Queue<T> {
    items: VecDeque<QueuedInput<T>>,
    controls: VecDeque<(u8, T)>,
    bytes: usize,
    closed: bool,
}
struct Shared<T> {
    queue: Mutex<Queue<T>>,
    ready: Condvar,
    capacity: usize,
    byte_capacity: usize,
}
pub struct InputSender<T>(Arc<Shared<T>>);
pub struct InputReceiver<T>(Arc<Shared<T>>);
pub fn input_channel<T>(
    capacity: usize,
    byte_capacity: usize,
) -> (InputSender<T>, InputReceiver<T>) {
    let shared = Arc::new(Shared {
        queue: Mutex::new(Queue {
            items: VecDeque::new(),
            controls: VecDeque::new(),
            bytes: 0,
            closed: false,
        }),
        ready: Condvar::new(),
        capacity,
        byte_capacity,
    });
    (InputSender(shared.clone()), InputReceiver(shared))
}
impl<T> InputSender<T> {
    /// Nonblocking admission: reliable overflow fails only the submitting session. A move
    /// may be dropped at capacity, but an adjacent queued move always keeps the latest position.
    pub fn send(&self, value: T, coalesce: Option<Coalesce>, bytes: usize) -> anyhow::Result<bool> {
        let mut queue = self.0.queue.lock().unwrap();
        anyhow::ensure!(!queue.closed, "input thread stopped");
        let replace = coalesce.is_some()
            && queue
                .items
                .back()
                .is_some_and(|tail| tail.coalesce == coalesce);
        let old_bytes = if replace {
            queue.items.back().unwrap().bytes
        } else {
            0
        };
        let next_bytes = queue.bytes.saturating_sub(old_bytes).saturating_add(bytes);
        if (!replace && queue.items.len() >= self.0.capacity) || next_bytes > self.0.byte_capacity {
            if matches!(coalesce, Some(Coalesce::Move { .. })) {
                return Ok(false);
            }
            anyhow::bail!("input queue capacity exceeded");
        }
        let item = QueuedInput {
            value,
            coalesce,
            bytes,
        };
        if replace {
            *queue.items.back_mut().unwrap() = item;
        } else {
            queue.items.push_back(item);
        }
        queue.bytes = next_bytes;
        self.0.ready.notify_one();
        Ok(true)
    }
    /// Two bounded latest-state lanes, independent of event/byte capacity.
    /// Transitions preempt events; callers merge any pending selection intent.
    pub fn send_latest(
        &self,
        lane: u8,
        value: T,
        merge: impl FnOnce(T, T) -> T,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(lane < 2, "invalid input control lane");
        let mut queue = self.0.queue.lock().unwrap();
        anyhow::ensure!(!queue.closed, "input thread stopped");
        let value = if let Some(i) = queue.controls.iter().position(|(key, _)| *key == lane) {
            merge(queue.controls.remove(i).unwrap().1, value)
        } else {
            value
        };
        queue.controls.push_back((lane, value));
        self.0.ready.notify_one();
        Ok(())
    }
    pub fn close(&self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.closed = true;
        queue.items.clear();
        queue.controls.clear();
        queue.bytes = 0;
        self.0.ready.notify_all();
    }
}
impl<T> Drop for InputSender<T> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.closed = true;
        self.0.ready.notify_all();
    }
}
impl<T> InputReceiver<T> {
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<T>, std::sync::mpsc::RecvTimeoutError> {
        let queue = self.0.queue.lock().unwrap();
        let (mut queue, _) = self
            .0
            .ready
            .wait_timeout_while(queue, timeout, |q| {
                q.items.is_empty() && q.controls.is_empty() && !q.closed
            })
            .unwrap();
        if let Some((_, control)) = queue.controls.pop_front() {
            Ok(Some(control))
        } else if let Some(item) = queue.items.pop_front() {
            queue.bytes -= item.bytes;
            Ok(Some(item.value))
        } else if queue.closed {
            Ok(None)
        } else {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        }
    }
}
impl<T> Drop for InputReceiver<T> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.closed = true;
        queue.items.clear();
        queue.controls.clear();
        queue.bytes = 0;
    }
}

/// With no selected source, only releases are allowed to clear previously held state.
pub fn allowed_without_source(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Pointer {
            action: PointerAction::LeftUp | PointerAction::RightUp,
            ..
        } | InputEvent::Key { down: false, .. }
    )
}

/// Measure consecutive lack of progress, rather than the total duration of a large batch.
#[derive(Default)]
pub struct SubmissionProgress {
    blocked_since: Option<Instant>,
}
impl SubmissionProgress {
    pub fn record(&mut self, sent: usize, now: Instant, limit: Duration) -> anyhow::Result<()> {
        if sent > 0 {
            self.blocked_since = None;
        } else {
            let since = *self.blocked_since.get_or_insert(now);
            anyhow::ensure!(
                now.duration_since(since) < limit,
                "SendInput blocked for 2 s (check desktop and integrity level)"
            );
        }
        Ok(())
    }
}

/// Only pointer position is disposable. Wheel deltas and gesture boundaries carry information.
pub fn disposable_motion(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Pointer {
            action: PointerAction::Move,
            ..
        }
    )
}

/// Advance only by the number accepted by the OS; a partial batch must not replay its prefix.
pub fn submit_in_order<T>(
    inputs: &[T],
    mut submit: impl FnMut(&[T]) -> anyhow::Result<usize>,
) -> anyhow::Result<()> {
    let mut offset = 0;
    while offset < inputs.len() {
        let sent = submit(&inputs[offset..])?;
        anyhow::ensure!(
            sent <= inputs.len() - offset,
            "invalid input submission count"
        );
        offset += sent;
    }
    Ok(())
}

pub fn should_focus(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Pointer {
            action: PointerAction::LeftDown | PointerAction::RightDown,
            ..
        } | InputEvent::Key { down: true, .. }
            | InputEvent::Text { .. }
    )
}
pub fn is_modifier(v: u16) -> bool {
    (0xa0..=0xa5).contains(&(v & 0xff)) || matches!(v & 0xff, 0x5b | 0x5c)
}
pub fn held_modifier(keys: &BTreeMap<u16, u16>, left: u16) -> bool {
    let left = left & 0xff;
    keys.values()
        .any(|v| v & 0xff == left || v & 0xff == left + 1)
}
pub fn scroll_delta(remainder: &mut f64, delta: f64, pixels: i32) -> i32 {
    if !remainder.is_finite() {
        *remainder = 0.;
    }
    if !delta.is_finite() {
        return 0;
    }
    let value = *remainder + delta.clamp(-100., 100.) * pixels.max(0) as f64 * 120. / 48.;
    let value = value.clamp(i32::MIN as f64, i32::MAX as f64);
    let whole = value.trunc() as i32;
    *remainder = value - whole as f64;
    whole
}
// Virtual keys use bit 8 as our local extended-key flag, stripped before SendInput.
pub fn modifier_keys(mode: KeyMode) -> [(u32, u16); 4] {
    [
        (17, 0xa0),
        (18, 0xa2),
        (19, 0xa4),
        (20, if mode == KeyMode::Exact { 0x15b } else { 0xa2 }),
    ]
}
pub fn hid(usage: u16) -> Option<u16> {
    hid_for_mode(usage, KeyMode::Alias)
}
pub fn hid_for_mode(usage: u16, mode: KeyMode) -> Option<u16> {
    if mode == KeyMode::Exact {
        match usage {
            0xe3 => return Some(0x15b),
            0xe7 => return Some(0x15c),
            _ => {}
        }
    }
    let vk = match usage {
        0x04..=0x1d => 0x41 + usage - 4,
        0x1e..=0x26 => 0x31 + usage - 0x1e,
        0x27 => 0x30,
        0x28 => 0x0d,
        0x29 => 0x1b,
        0x2a => 8,
        0x2b => 9,
        0x2c => 0x20,
        0x2d => 0xbd,
        0x2e => 0xbb,
        0x2f => 0xdb,
        0x30 => 0xdd,
        0x31 | 0x32 => 0xdc,
        0x33 => 0xba,
        0x34 => 0xde,
        0x35 => 0xc0,
        0x36 => 0xbc,
        0x37 => 0xbe,
        0x38 => 0xbf,
        0x39 => 0x14,
        0x3a..=0x45 => 0x70 + usage - 0x3a,
        0x46 => 0x2c,
        0x47 => 0x91,
        0x48 => 0x13,
        0x49 => 0x2d,
        0x4a => 0x24,
        0x4b => 0x21,
        0x4c => 0x2e,
        0x4d => 0x23,
        0x4e => 0x22,
        0x4f => 0x27,
        0x50 => 0x25,
        0x51 => 0x28,
        0x52 => 0x26,
        0x53 => 0x90,
        0x54 => 0x6f,
        0x55 => 0x6a,
        0x56 => 0x6d,
        0x57 => 0x6b,
        0x58 => 0x10d,
        0x59..=0x61 => 0x61 + usage - 0x59,
        0x62 => 0x60,
        0x63 => 0x6e,
        0x65 => 0x5d,
        0x68..=0x73 => 0x7c + usage - 0x68,
        0xe0 | 0xe3 => 0xa2,
        0xe1 => 0xa0,
        0xe2 => 0xa4,
        0xe4 | 0xe7 => 0xa3,
        0xe5 => 0xa1,
        0xe6 => 0xa5,
        _ => return None,
    };
    Some(
        vk | if matches!(usage, 0x46 | 0x49..=0x54 | 0x65 | 0xe4 | 0xe6 | 0xe7) {
            0x100
        } else {
            0
        },
    )
}

/// Source restarts restore capture geometry without foreground activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlacementIntent {
    Viewport,
    Restart,
    Pick,
}
impl PlacementIntent {
    pub fn restores(self) -> bool {
        self != Self::Viewport
    }
    pub fn activates(self) -> bool {
        self == Self::Pick
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key_event(hid_usage: u16, down: bool, modifiers: u64) -> InputEvent {
        InputEvent::Key {
            hid_usage,
            down,
            modifiers,
        }
    }
    #[test]
    fn epoch_change_during_receive_resets_before_filtering_and_only_once() {
        let mut epoch = 10;
        let mut chord = CadChord::default();
        for usage in [0xe0, 0xe2] {
            chord.filter(&key_event(usage, true, 0), true);
        }
        reset_input_epoch(&mut epoch, 10, || panic!("unchanged loop-top epoch"));
        // The receive woke on the first event in epoch 11. Release injected
        // keys and reset chord state before that event can observe old Ctrl/Alt.
        let mut injected = vec![0xe0, 0xe2];
        reset_input_epoch(&mut epoch, 11, || {
            injected.clear();
            chord.reset_modifiers();
        });
        assert!(injected.is_empty());
        assert_eq!(epoch, 11);
        assert_eq!(
            chord.filter(&key_event(0x4c, true, 0), true),
            CadAction::Pass
        );
        chord.filter(&key_event(0x4c, false, 0), true);
        chord.filter(&key_event(0xe0, true, 0), true);
        // The next loop must preserve the new epoch's first modifier.
        reset_input_epoch(&mut epoch, 11, || panic!("already reset on receive"));
        chord.filter(&key_event(0xe2, true, 0), true);
        assert_eq!(
            chord.filter(&key_event(0x4c, true, 0), true),
            CadAction::Request
        );
    }
    #[test]
    fn passed_delete_repeats_and_up_stay_passed_when_ctrl_alt_arrive() {
        let mut chord = CadChord::default();
        assert_eq!(
            chord.filter(&key_event(0x4c, true, 0), true),
            CadAction::Pass
        );
        for usage in [0xe0, 0xe2] {
            chord.filter(&key_event(usage, true, 0), true);
        }
        for _ in 0..3 {
            assert_eq!(
                chord.filter(&key_event(0x4c, true, (1 << 18) | (1 << 19)), true),
                CadAction::Pass
            );
        }
        assert_eq!(
            chord.filter(&key_event(0x4c, false, 0), true),
            CadAction::Pass
        );
        assert_eq!(
            chord.filter(&key_event(0x4c, true, 0), true),
            CadAction::Request
        );
    }
    #[test]
    fn epoch_reset_forgets_passed_delete_but_preserves_swallowed_delete() {
        let flags = (1 << 18) | (1 << 19);
        let mut chord = CadChord::default();
        chord.filter(&key_event(0x4c, true, 0), true);
        chord.reset_modifiers();
        assert_eq!(
            chord.filter(&key_event(0x4c, true, flags), true),
            CadAction::Request
        );
        chord.reset_modifiers();
        assert_eq!(
            chord.filter(&key_event(0x4c, false, 0), true),
            CadAction::Swallow
        );
    }
    #[test]
    fn cad_flags_held_usages_and_both_in_either_mode() {
        for _mode in [KeyMode::Alias, KeyMode::Exact] {
            for (control, alt) in [(0xe0, 0xe2), (0xe4, 0xe6)] {
                for (held, flags) in [(false, true), (true, false), (true, true)] {
                    let mut chord = CadChord::default();
                    if held {
                        for usage in [control, alt] {
                            assert_eq!(
                                chord.filter(&key_event(usage, true, 0), true),
                                CadAction::Pass
                            );
                        }
                    }
                    let flags = if flags { (1 << 18) | (1 << 19) } else { 0 };
                    assert_eq!(
                        chord.filter(&key_event(0x4c, true, flags), true),
                        CadAction::Request
                    );
                    assert_eq!(
                        chord.filter(&key_event(0x4c, true, flags), true),
                        CadAction::Swallow
                    );
                    chord.reset_modifiers(); // The OS switched to Winlogon after SAS.
                    assert_eq!(
                        chord.filter(&key_event(0x4c, false, 0), false),
                        CadAction::Swallow
                    );
                    assert_eq!(
                        chord.filter(&key_event(0x4c, true, 0), true),
                        CadAction::Pass
                    );
                }
            }
        }
    }
    #[test]
    fn cad_never_uses_command_aliases_or_unpaired_clients() {
        for mode in [KeyMode::Alias, KeyMode::Exact] {
            for command in [0xe3, 0xe7] {
                let mut chord = CadChord::default();
                // Normal translation aliases GUI to Ctrl only in Alias mode.
                assert_eq!(
                    hid_for_mode(command, mode).unwrap() & 0xff,
                    if mode == KeyMode::Alias {
                        if command == 0xe3 { 0xa2 } else { 0xa3 }
                    } else if command == 0xe3 {
                        0x5b
                    } else {
                        0x5c
                    }
                );
                for usage in [command, 0xe2] {
                    chord.filter(&key_event(usage, true, 0), true);
                }
                for flags in [0, (1 << 20) | (1 << 19)] {
                    assert_eq!(
                        chord.filter(&key_event(0x4c, true, flags), true),
                        CadAction::Pass
                    );
                    assert_eq!(
                        chord.filter(&key_event(0x4c, false, flags), true),
                        CadAction::Pass
                    );
                }
            }
            let mut chord = CadChord::default();
            for usage in [0xe0, 0xe2] {
                chord.filter(&key_event(usage, true, 0), false);
            }
            assert_eq!(
                chord.filter(&key_event(0x4c, true, (1 << 18) | (1 << 19)), false),
                CadAction::Pass
            );
        }
    }
    #[test]
    fn cad_requires_delete_down_and_both_real_modifiers() {
        for (usage, down, flags) in [
            (0x4c, false, (1 << 18) | (1 << 19)),
            (0x2a, true, (1 << 18) | (1 << 19)),
            (0x4c, true, 1 << 18),
            (0x4c, true, 1 << 19),
        ] {
            assert_eq!(
                CadChord::default().filter(&key_event(usage, down, flags), true),
                CadAction::Pass
            );
        }
        let mut chord = CadChord::default();
        for usage in [0xe0, 0xe2] {
            chord.filter(&key_event(usage, true, 0), true);
            chord.filter(&key_event(usage, false, 0), true);
        }
        assert_eq!(
            chord.filter(&key_event(0x4c, true, 0), true),
            CadAction::Pass
        );
    }
    fn pointer(action: PointerAction) -> InputEvent {
        InputEvent::Pointer {
            action,
            x: 0.5,
            y: 0.5,
        }
    }
    fn recv<T>(receiver: &InputReceiver<T>) -> T {
        receiver.recv_timeout(Duration::ZERO).unwrap().unwrap()
    }
    fn motion(session: usize) -> Option<Coalesce> {
        event_coalesce(
            session,
            StreamSource::Window { id: 1 },
            &pointer(PointerAction::Move),
        )
    }
    fn fit() -> Option<Coalesce> {
        fit_coalesce(StreamSource::Window { id: 1 }, false)
    }
    #[test]
    fn transitions_survive_full_event_and_byte_capacity_and_keep_latest_state() {
        let (tx, rx) = input_channel(1, 1);
        tx.send(1, None, 1).unwrap();
        assert!(tx.send(2, None, 1).is_err());
        for latest in 10..100 {
            tx.send_latest(0, latest, |_, new| new).unwrap();
        }
        tx.send_latest(1, 200, |_, new| new).unwrap();
        assert_eq!(rx.recv_timeout(Duration::ZERO).unwrap(), Some(99));
        assert_eq!(rx.recv_timeout(Duration::ZERO).unwrap(), Some(200));
        assert_eq!(rx.recv_timeout(Duration::ZERO).unwrap(), Some(1));
        assert!(rx.recv_timeout(Duration::ZERO).is_err());
        tx.close();
        assert!(tx.send_latest(0, 9, |_, new| new).is_err());
    }
    #[test]
    fn trailing_moves_keep_latest_even_at_capacity() {
        let (sender, receiver) = input_channel(1, 64);
        for position in 0..10_000 {
            assert!(sender.send(position, motion(1), 8).unwrap());
        }
        assert!(!sender.send(42, motion(2), 8).unwrap());
        assert_eq!(recv(&receiver), 9999);
    }
    #[test]
    fn coalescing_never_crosses_input_or_selection_barriers() {
        let (sender, receiver) = input_channel(32, 1024);
        // Each None stands for a key, text, button, wheel, release or selecting Fit barrier.
        for barrier in ["key", "text", "button", "wheel", "release", "select"] {
            sender.send("old move", motion(1), 8).unwrap();
            sender.send("latest move", motion(1), 8).unwrap();
            sender.send(barrier, None, 8).unwrap();
            sender.send("old fit", fit(), 8).unwrap();
            sender.send("latest fit", fit(), 8).unwrap();
        }
        for barrier in ["key", "text", "button", "wheel", "release", "select"] {
            assert_eq!(recv(&receiver), "latest move");
            assert_eq!(recv(&receiver), barrier);
            assert_eq!(recv(&receiver), "latest fit");
        }
    }
    #[test]
    fn source_and_session_changes_do_not_coalesce() {
        let (sender, receiver) = input_channel(4, 64);
        sender.send(1, motion(1), 8).unwrap();
        sender.send(2, motion(2), 8).unwrap();
        sender.send(3, fit(), 8).unwrap();
        sender
            .send(
                4,
                Some(Coalesce::Fit {
                    source: StreamSource::Window { id: 2 },
                }),
                8,
            )
            .unwrap();
        for expected in 1..=4 {
            assert_eq!(recv(&receiver), expected);
        }
    }
    #[test]
    fn reliable_queue_is_bounded_by_items_and_bytes_and_recovers() {
        let (sender, receiver) = input_channel(2, 10);
        sender.send(1, None, 6).unwrap();
        assert!(sender.send(2, None, 6).is_err());
        sender.send(2, None, 4).unwrap();
        assert!(sender.send(3, None, 0).is_err());
        assert_eq!(recv(&receiver), 1);
        sender.send(3, None, 6).unwrap();
        assert_eq!(recv(&receiver), 2);
        assert_eq!(recv(&receiver), 3);
        drop(receiver);
        assert!(sender.send(4, None, 1).is_err());
    }
    #[test]
    fn typing_during_stalled_resize_preserves_each_character() {
        let (sender, receiver) = input_channel(128, 4096);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        sender.send("fit".to_owned(), fit(), 8).unwrap();
        let worker = std::thread::spawn(move || {
            assert_eq!(recv(&receiver), "fit");
            ready_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            let mut text = String::new();
            while let Some(value) = receiver.recv_timeout(Duration::ZERO).unwrap() {
                if value != "fit" && value != "move" {
                    text.push_str(&value);
                }
            }
            text
        });
        ready_rx.recv().unwrap();
        let expected = "stage two clipboard test 😀\n";
        for c in expected.chars() {
            for _ in 0..100 {
                sender.send("move".to_owned(), motion(1), 8).unwrap();
            }
            sender.send(c.to_string(), None, 4).unwrap();
            sender.send("old fit".to_owned(), fit(), 8).unwrap();
            sender.send("fit".to_owned(), fit(), 8).unwrap();
        }
        drop(sender);
        resume_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), expected);
    }
    #[test]
    fn actual_key_text_button_scroll_and_select_commands_are_barriers() {
        let source = StreamSource::Window { id: 1 };
        for event in [
            pointer(PointerAction::LeftDown),
            pointer(PointerAction::LeftUp),
            pointer(PointerAction::RightDown),
            pointer(PointerAction::RightUp),
            InputEvent::Text {
                text: "sample".into(),
            },
            InputEvent::Key {
                hid_usage: 4,
                down: true,
                modifiers: 0,
            },
            InputEvent::Key {
                hid_usage: 4,
                down: false,
                modifiers: 0,
            },
            InputEvent::Scroll {
                x: 0.,
                y: 0.,
                dx: 1.,
                dy: 1.,
            },
            InputEvent::ScrollGesture {
                phase: crate::payloads::ScrollPhase::Began,
                x: 0.,
                y: 0.,
            },
        ] {
            assert_eq!(event_coalesce(1, source, &event), None);
        }
        assert_eq!(fit_coalesce(source, true), None);
        assert!(fit_coalesce(source, false).is_some());
    }
    #[test]
    fn stop_discards_pending_work_and_wakes_receiver() {
        let (sender, receiver) = input_channel(1, 64);
        sender.send(1, None, 8).unwrap();
        sender.close();
        assert!(receiver.recv_timeout(Duration::ZERO).unwrap().is_none());
        assert!(sender.send(2, None, 8).is_err());
    }
    #[test]
    fn none_source_allows_only_releases() {
        for action in [
            PointerAction::Move,
            PointerAction::LeftDown,
            PointerAction::RightDown,
        ] {
            assert!(!allowed_without_source(&pointer(action)));
        }
        for action in [PointerAction::LeftUp, PointerAction::RightUp] {
            assert!(allowed_without_source(&pointer(action)));
        }
        for down in [true, false] {
            assert_eq!(
                allowed_without_source(&InputEvent::Key {
                    hid_usage: 4,
                    down,
                    modifiers: 0
                }),
                !down
            );
        }
        for event in [
            InputEvent::Text {
                text: "ignored".into(),
            },
            InputEvent::Scroll {
                x: 0.,
                y: 0.,
                dx: 1.,
                dy: 1.,
            },
            InputEvent::ScrollGesture {
                phase: crate::payloads::ScrollPhase::Began,
                x: 0.,
                y: 0.,
            },
        ] {
            assert!(!allowed_without_source(&event));
        }
    }
    #[test]
    fn send_batch_progress_resets_stall_clock() {
        let start = Instant::now();
        let limit = Duration::from_secs(2);
        let mut progress = SubmissionProgress::default();
        progress.record(0, start, limit).unwrap();
        progress
            .record(1, start + Duration::from_millis(1900), limit)
            .unwrap();
        // More than 2 seconds overall, but a fresh zero-progress interval.
        progress
            .record(0, start + Duration::from_secs(5), limit)
            .unwrap();
        progress
            .record(0, start + Duration::from_millis(6999), limit)
            .unwrap();
        assert!(
            progress
                .record(0, start + Duration::from_secs(7), limit)
                .is_err()
        );
        progress
            .record(1, start + Duration::from_secs(8), limit)
            .unwrap();
        progress
            .record(0, start + Duration::from_secs(20), limit)
            .unwrap();
    }
    #[test]
    fn partial_submission_retries_only_suffix_before_later_events() {
        let inputs = [1, 2, 3, 4, 5, 6];
        let mut accepted = vec![];
        let mut counts = [2, 0, 1, 3].into_iter();
        submit_in_order(&inputs, |remaining| {
            let count = counts.next().unwrap();
            assert_eq!(remaining, &inputs[accepted.len()..]);
            accepted.extend_from_slice(&remaining[..count]);
            Ok(count)
        })
        .unwrap();
        assert_eq!(accepted, inputs);
        let mut calls = 0;
        assert!(
            submit_in_order(&inputs, |_| {
                calls += 1;
                anyhow::bail!("blocked")
            })
            .is_err()
        );
        assert_eq!(calls, 1);
    }
    #[test]
    fn focus_only_for_explicit_presses_and_text() {
        for action in [
            PointerAction::Move,
            PointerAction::LeftUp,
            PointerAction::RightUp,
        ] {
            assert!(!should_focus(&InputEvent::Pointer {
                action,
                x: 0.,
                y: 0.
            }));
        }
        assert!(!should_focus(&InputEvent::Key {
            hid_usage: 4,
            down: false,
            modifiers: 0
        }));
        assert!(should_focus(&InputEvent::Key {
            hid_usage: 4,
            down: true,
            modifiers: 0
        }));
        assert!(should_focus(&InputEvent::Text {
            text: "hello".into()
        }));
        assert!(should_focus(&InputEvent::Pointer {
            action: PointerAction::LeftDown,
            x: 0.,
            y: 0.
        }));
    }
    #[test]
    fn extended_keys_and_right_modifiers() {
        for usage in [
            0x46, 0x49, 0x4a, 0x4b, 0x4c, 0x4d, 0x4e, 0x4f, 0x50, 0x51, 0x52, 0x53, 0x54, 0x65,
            0xe4, 0xe6, 0xe7,
        ] {
            assert_ne!(hid(usage).unwrap() & 0x100, 0);
        }
        let keys = BTreeMap::from([
            (0xe4, hid(0xe4).unwrap()),
            (0xe5, hid(0xe5).unwrap()),
            (0xe6, hid(0xe6).unwrap()),
        ]);
        for left in [0xa0, 0xa2, 0xa4] {
            assert!(held_modifier(&keys, left));
        }
        assert!(is_modifier(hid(0xe4).unwrap()));
    }
    #[test]
    fn control_command_aliases_have_distinct_ownership() {
        let mut keys = BTreeMap::from([(0xe0, hid(0xe0).unwrap()), (0xe3, hid(0xe3).unwrap())]);
        let vk = keys.remove(&0xe0).unwrap();
        assert!(keys.values().any(|v| *v == vk));
        keys.remove(&0xe3);
        assert!(!held_modifier(&keys, 0xa2));
    }
    #[test]
    fn scroll_recovers_from_extreme_values_and_preserves_fraction() {
        let mut r = f64::INFINITY;
        scroll_delta(&mut r, 1e308, i32::MAX);
        assert!(r.is_finite() && r.abs() < 1.);
        assert_eq!(scroll_delta(&mut r, f64::NAN, 100), 0);
        r = 0.;
        assert_eq!(scroll_delta(&mut r, 0.001, 100), 0);
        assert_eq!(scroll_delta(&mut r, 0.001, 100), 0);
        assert_eq!(scroll_delta(&mut r, 0.002, 100), 1);
    }
}

#[cfg(test)]
mod key_mode_tests {
    use super::*;
    #[test]
    fn hello_exact_is_the_only_opt_in() {
        for (keys, mode) in [
            (None, KeyMode::Alias),
            (Some("alias"), KeyMode::Alias),
            (Some("EXACT"), KeyMode::Alias),
            (Some("future"), KeyMode::Alias),
            (Some("exact"), KeyMode::Exact),
        ] {
            let hello = crate::payloads::Hello {
                keys: keys.map(str::to_owned),
                ..Default::default()
            };
            assert_eq!(hello.key_mode(), mode);
        }
    }
    #[test]
    fn gui_usages_and_modifier_flags_share_the_negotiated_mode() {
        for (mode, left, right, command) in [
            (KeyMode::Alias, 0xa2, 0x1a3, 0xa2),
            (KeyMode::Exact, 0x15b, 0x15c, 0x15b),
        ] {
            assert_eq!(hid_for_mode(0xe3, mode), Some(left));
            assert_eq!(hid_for_mode(0xe7, mode), Some(right));
            assert_eq!(modifier_keys(mode)[3], (20, command));
            assert!(is_modifier(left) && is_modifier(right));
            assert!(held_modifier(&BTreeMap::from([(0xe7, right)]), command));
            for usage in [0x06, 0xe0, 0xe1, 0xe2, 0xe4, 0xe5, 0xe6] {
                assert_eq!(hid_for_mode(usage, mode), hid(usage));
            }
        }
    }
}
