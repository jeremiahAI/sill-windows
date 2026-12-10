//! Port of Sill's LockPolicy.swift (Apache-2.0, Noah Saffer), changed for Windows.
//! No OS types: unknown witnesses fail closed; secure desktop is not a session lock.
use crate::{payloads::StreamSource, wire::kind};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reading {
    Unlocked,
    SecureDesktop,
    ScreenLocked,
    OffConsole,
}
impl Reading {
    pub fn locked(self) -> bool {
        matches!(self, Self::ScreenLocked | Self::OffConsole)
    }
    pub fn protected(self) -> bool {
        self != Self::Unlocked
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    NotRead,
    Default,
    Secure,
    Unknown,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Witness {
    #[default]
    NotRead,
    Unreadable,
    Known(Reading),
}
impl Witness {
    pub fn read(value: Option<Reading>) -> Self {
        value.map_or(Self::Unreadable, Self::Known)
    }
    fn or(self, fallback: Reading) -> Reading {
        match self {
            Self::Known(r) => r,
            _ => fallback,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    ScreenLocked,
    ScreenUnlocked,
    OffConsole,
    OnConsole,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Witnesses {
    pub console: Witness,
    pub session: Witness,
    pub desktop: Desktop,
    pub screen_note: bool,
    pub console_note: bool,
}
impl Default for Witnesses {
    fn default() -> Self {
        Self {
            console: Witness::NotRead,
            session: Witness::NotRead,
            desktop: Desktop::NotRead,
            screen_note: false,
            console_note: false,
        }
    }
}
impl Witnesses {
    pub fn reading(self) -> Reading {
        let others = self
            .console
            .or(Reading::OffConsole)
            .max(self.session.or(Reading::ScreenLocked))
            .max(if self.screen_note {
                Reading::ScreenLocked
            } else {
                Reading::Unlocked
            })
            .max(if self.console_note {
                Reading::OffConsole
            } else {
                Reading::Unlocked
            });
        if others.protected() {
            return others;
        }
        match self.desktop {
            Desktop::Default => Reading::Unlocked,
            Desktop::Secure => Reading::SecureDesktop,
            Desktop::NotRead | Desktop::Unknown => Reading::ScreenLocked,
        }
    }
    fn ready(self) -> bool {
        self.console != Witness::NotRead
            && self.session != Witness::NotRead
            && self.desktop != Desktop::NotRead
    }
}
/// How long after a lock, secure-desktop or unlock change failed captures retry quickly.
pub const FAST_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
pub const FAST_RETRY: std::time::Duration = std::time::Duration::from_millis(250);
/// Capture retry delay: quick right after a gate change, the normal backoff otherwise.
pub fn capture_retry(
    now: std::time::Instant,
    fast_until: std::time::Instant,
    normal: std::time::Duration,
) -> std::time::Duration {
    if now < fast_until {
        FAST_RETRY.min(normal)
    } else {
        normal
    }
}
#[derive(Default, Debug)]
pub struct Reader {
    effective: Option<Reading>,
    since: Option<Duration>,
    pub witnesses: Witnesses,
}
impl Reader {
    pub const SETTLE: Duration = Duration::from_secs(2);
    pub fn gate(&self) -> Reading {
        self.effective.unwrap_or(Reading::OffConsole)
    }
    pub fn note(&mut self, note: Note) {
        match note {
            Note::ScreenLocked => self.witnesses.screen_note = true,
            Note::ScreenUnlocked => self.witnesses.screen_note = false,
            Note::OffConsole => self.witnesses.console_note = true,
            Note::OnConsole => self.witnesses.console_note = false,
        }
    }
    pub fn observe(&mut self, console: Witness, session: Witness, desktop: Desktop) {
        if console == Witness::Known(Reading::Unlocked)
            && self.witnesses.console == Witness::Known(Reading::OffConsole)
        {
            self.witnesses.console_note = false;
        }
        if session == Witness::Known(Reading::Unlocked)
            && self.witnesses.session == Witness::Known(Reading::ScreenLocked)
        {
            self.witnesses.screen_note = false;
        }
        self.witnesses.console = console;
        self.witnesses.session = session;
        self.witnesses.desktop = desktop;
    }
    pub fn look(&mut self, witnesses: Witnesses, now: Duration) -> Option<Reading> {
        self.witnesses = witnesses;
        if !witnesses.ready() {
            return None;
        }
        let raw = witnesses.reading();
        let next = if self.effective.is_none() || raw.locked() {
            self.since = None;
            raw
        } else if self.gate().locked() {
            // Winlogon/UAC cannot contribute any time towards an unlock.
            if raw != Reading::Unlocked {
                self.since = None;
                return None;
            }
            let since = *self.since.get_or_insert(now);
            if now.saturating_sub(since) < Self::SETTLE {
                return None;
            }
            self.since = None;
            raw
        } else {
            self.since = None;
            raw
        };
        if self.effective == Some(next) {
            return None;
        }
        self.effective = Some(next);
        Some(next)
    }
}
pub use sill_core::wire::{Picture, VideoTag};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub reading: Reading,
    pub epoch: u64,
}
impl Snapshot {
    pub fn allows_video(self, tag: Option<VideoTag>) -> bool {
        let Some(tag) = tag else {
            return !self.reading.protected();
        };
        tag.epoch == self.epoch && !withheld(kind::FRAME, tag.picture, self.reading)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allowed {
    pub windows: bool,
    pub apps_and_icons: bool,
    pub launches: bool,
    pub sound: bool,
    pub clipboard: bool,
    pub pointer: bool,
    pub gestures: bool,
    pub virtual_display: bool,
    pub secure_picture: bool,
    pub input: Input,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Everyone,
    Paired,
    Nobody,
}
pub fn allowed(r: Reading) -> Allowed {
    let normal = r == Reading::Unlocked;
    Allowed {
        windows: normal,
        apps_and_icons: !r.locked(),
        launches: normal,
        sound: normal,
        clipboard: normal,
        pointer: normal,
        gestures: normal,
        virtual_display: normal,
        secure_picture: matches!(r, Reading::ScreenLocked | Reading::SecureDesktop),
        input: match r {
            Reading::Unlocked => Input::Everyone,
            Reading::ScreenLocked | Reading::SecureDesktop => Input::Paired,
            Reading::OffConsole => Input::Nobody,
        },
    }
}
pub fn withheld(k: u8, picture: Picture, r: Reading) -> bool {
    if !r.protected() {
        return picture != Picture::Source && matches!(k, kind::FRAME | kind::PARAMETER_SETS);
    }
    match k {
        kind::FRAME | kind::PARAMETER_SETS => match picture {
            Picture::Placeholder => false,
            Picture::Secure => !allowed(r).secure_picture,
            Picture::Source => true,
        },
        kind::THUMBNAIL | kind::APP_ICON | kind::APP_LIST => r.locked(),
        kind::CURSOR_SHAPE
        | kind::MAC_POINTER
        | kind::CLIPBOARD
        | kind::AUDIO
        | kind::TEXT_FOCUS => true,
        _ => false,
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    PickWindow,
    PickDesktop,
    PickNone,
    NextDisplay,
    Launch,
    WindowCommand,
    Menu,
    Gesture,
    ClipboardText,
    Input { lets_go: bool },
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Take,
    LetGo,
    Refuse,
}
pub fn decide(request: Request, arrived: Reading, handled: Reading, paired: bool) -> Decision {
    let r = arrived.max(handled);
    if !r.protected() {
        return Decision::Take;
    }
    match request {
        Request::PickDesktop | Request::PickNone
            if arrived == Reading::SecureDesktop || handled == Reading::SecureDesktop =>
        {
            Decision::Refuse
        }
        Request::PickDesktop | Request::PickNone | Request::Other => Decision::Take,
        Request::Input { lets_go } => {
            if paired && r != Reading::OffConsole {
                Decision::Take
            } else if lets_go {
                Decision::LetGo
            } else {
                Decision::Refuse
            }
        }
        _ => Decision::Refuse,
    }
}
/// Coordinator intent survives coalesced lock/unlock changes; explicit picks win.
#[derive(Clone, Default, Debug)]
pub struct Restore {
    pending: bool,
    window: Option<u32>,
    revision: u64,
}
impl Restore {
    pub fn lock_began(&mut self, source: StreamSource) {
        self.pending = !matches!(source, StreamSource::None {});
        if !self.pending {
            self.window = None;
        }
        if let StreamSource::Window { id } = source {
            self.window = Some(id);
        }
    }
    pub fn pick(&mut self, source: StreamSource, r: Reading) -> StreamSource {
        self.pending = false;
        self.revision += 1;
        if r.protected()
            && let StreamSource::Window { id } = source
        {
            self.window = Some(id);
            return StreamSource::Desktop {};
        }
        self.window = None;
        source
    }
    pub fn pending(&self) -> bool {
        self.pending
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn after_unlock(&mut self, listed: &[u32], expected: u64) -> Option<StreamSource> {
        if expected != self.revision {
            return None;
        }
        self.pending = false;
        Some(match self.window.take().filter(|id| listed.contains(id)) {
            Some(id) => StreamSource::Window { id },
            None => StreamSource::Desktop {},
        })
    }
    pub fn clear(&mut self) {
        self.pending = false;
        self.window = None;
        self.revision += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const U: Reading = Reading::Unlocked;
    const S: Reading = Reading::SecureDesktop;
    const L: Reading = Reading::ScreenLocked;
    const O: Reading = Reading::OffConsole;
    fn witnesses(r: Reading) -> Witnesses {
        Witnesses {
            console: Witness::Known(if r == O { O } else { U }),
            session: Witness::Known(if r == L { L } else { U }),
            screen_note: false,
            console_note: false,
            desktop: if r == S {
                Desktop::Secure
            } else {
                Desktop::Default
            },
        }
    }
    #[test]
    fn every_witness_combination_fails_closed() {
        for a in [None, Some(U), Some(L), Some(O)] {
            for b in [None, Some(U), Some(L), Some(O)] {
                for c in [None, Some(U), Some(L), Some(O)] {
                    for d in [Desktop::Default, Desktop::Secure, Desktop::Unknown] {
                        let w = Witnesses {
                            console: Witness::read(a),
                            session: Witness::read(b),
                            screen_note: c != Some(U),
                            console_note: c == Some(O),
                            desktop: d,
                        };
                        let expected = a.unwrap_or(O).max(b.unwrap_or(L)).max(c.unwrap_or(L));
                        let expected = if expected != U {
                            expected
                        } else {
                            match d {
                                Desktop::Default => U,
                                Desktop::Secure => S,
                                Desktop::NotRead | Desktop::Unknown => L,
                            }
                        };
                        assert_eq!(w.reading(), expected);
                    }
                }
            }
        }
    }
    #[test]
    fn unknown_first_settle_flap_and_secure_return() {
        let mut r = Reader::default();
        assert_eq!(r.gate(), O);
        r.look(Witnesses::default(), Duration::ZERO);
        assert_eq!(r.look(witnesses(U), Duration::from_secs(1)), Some(U));
        assert_eq!(r.look(witnesses(U), Duration::from_millis(2999)), None);
        assert_eq!(r.look(witnesses(U), Duration::from_secs(3)), None);
        assert_eq!(r.look(witnesses(L), Duration::from_secs(4)), Some(L));
        r.look(witnesses(U), Duration::from_secs(5));
        r.look(witnesses(U), Duration::from_millis(6999));
        assert_eq!(r.gate(), L);
        r.look(witnesses(L), Duration::from_secs(7));
        r.look(witnesses(U), Duration::from_secs(8));
        assert_eq!(r.look(witnesses(U), Duration::from_secs(10)), Some(U));
        assert_eq!(r.look(witnesses(S), Duration::from_secs(11)), Some(S));
        assert_eq!(r.look(witnesses(U), Duration::from_secs(12)), Some(U));
    }
    #[test]
    fn secure_desktop_at_start_is_immediate_without_exposing_the_source() {
        let mut reader = Reader::default();
        assert_eq!(reader.look(witnesses(S), Duration::ZERO), Some(S));
        assert_eq!(reader.look(witnesses(S), Duration::from_secs(2)), None);
        assert!(withheld(kind::FRAME, Picture::Source, reader.gate()));
        reader.look(witnesses(L), Duration::from_secs(3));
        reader.look(witnesses(S), Duration::from_secs(4));
        assert_eq!(reader.look(witnesses(L), Duration::from_secs(5)), None);
        assert_eq!(reader.gate(), L);
    }
    #[test]
    fn all_requests_at_arrival_and_handling() {
        for a in [U, S, L, O] {
            for b in [U, S, L, O] {
                for paired in [false, true] {
                    for req in [
                        Request::PickWindow,
                        Request::PickDesktop,
                        Request::PickNone,
                        Request::NextDisplay,
                        Request::Launch,
                        Request::WindowCommand,
                        Request::Menu,
                        Request::Gesture,
                        Request::ClipboardText,
                        Request::Input { lets_go: false },
                        Request::Input { lets_go: true },
                        Request::Other,
                    ] {
                        let r = a.max(b);
                        let result = decide(req, a, b, paired);
                        assert_eq!(result, decide(req, b, a, paired));
                        if r == U
                            || matches!(req, Request::Other)
                            || (matches!(req, Request::PickDesktop | Request::PickNone)
                                && a != S
                                && b != S)
                        {
                            assert_eq!(result, Decision::Take);
                        } else if let Request::Input { lets_go } = req {
                            assert_eq!(
                                result,
                                if paired && r != O {
                                    Decision::Take
                                } else if lets_go {
                                    Decision::LetGo
                                } else {
                                    Decision::Refuse
                                }
                            );
                        } else {
                            assert_eq!(result, Decision::Refuse);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn every_wire_kind_and_picture() {
        for r in [U, S, L, O] {
            for k in 0..=255 {
                for p in [Picture::Source, Picture::Secure, Picture::Placeholder] {
                    let expected = match k {
                        0 | 1 => match r {
                            U => p != Picture::Source,
                            O => p != Picture::Placeholder,
                            _ => p == Picture::Source,
                        },
                        3..=5 => r.locked(),
                        14 | 26 | 32 | 43 | 64 => r.protected(),
                        _ => false,
                    };
                    assert_eq!(withheld(k, p, r), expected, "{r:?} {k} {p:?}");
                }
            }
        }
        assert!(
            !Snapshot {
                reading: L,
                epoch: 2
            }
            .allows_video(Some(VideoTag {
                picture: Picture::Source,
                epoch: 1
            }))
        );
        assert!(
            !Snapshot {
                reading: U,
                epoch: 3
            }
            .allows_video(Some(VideoTag {
                picture: Picture::Source,
                epoch: 1
            }))
        );
    }
    #[test]
    fn coalesced_changes_and_pick_wins() {
        let mut restore = Restore::default();
        restore.lock_began(StreamSource::Window { id: 7 });
        let rev = restore.revision();
        assert_eq!(
            restore.after_unlock(&[7], rev),
            Some(StreamSource::Window { id: 7 })
        );
        restore.lock_began(StreamSource::Window { id: 8 });
        let rev = restore.revision();
        restore.pick(StreamSource::Window { id: 9 }, U);
        assert_eq!(restore.after_unlock(&[8, 9], rev), None);
        restore.pick(StreamSource::Window { id: 8 }, L);
        assert_eq!(
            restore.after_unlock(&[], restore.revision()),
            Some(StreamSource::Desktop {})
        );
        assert!(!allowed(O).secure_picture);
        assert!(!allowed(L).virtual_display);
    }
}

#[cfg(test)]
mod lock_regression_tests {
    use super::*;
    const U: Witness = Witness::Known(Reading::Unlocked);
    const L: Witness = Witness::Known(Reading::ScreenLocked);
    const O: Witness = Witness::Known(Reading::OffConsole);
    #[test]
    fn none_at_lock_has_no_restore_intent() {
        let mut restore = Restore::default();
        restore.lock_began(StreamSource::Window { id: 7 });
        assert!(restore.pending());
        restore.lock_began(StreamSource::None {});
        assert!(!restore.pending());
        assert_eq!(restore.window, None);
        restore.lock_began(StreamSource::Desktop {});
        assert!(restore.pending());
        assert_eq!(
            restore.after_unlock(&[7], restore.revision()),
            Some(StreamSource::Desktop {})
        );
    }
    fn look(r: &mut Reader, seconds: u64) -> Option<Reading> {
        r.look(r.witnesses, Duration::from_secs(seconds))
    }
    #[test]
    fn notes_keep_screen_and_console_latches_independent() {
        for reverse in [false, true] {
            let mut r = Reader::default();
            r.observe(U, U, Desktop::Default);
            assert_eq!(look(&mut r, 0), Some(Reading::Unlocked));
            let notes = if reverse {
                [Note::ScreenLocked, Note::OffConsole]
            } else {
                [Note::OffConsole, Note::ScreenLocked]
            };
            for note in notes {
                r.note(note);
                look(&mut r, 1);
            }
            assert_eq!(r.gate(), Reading::OffConsole);
            r.note(Note::ScreenUnlocked);
            assert_eq!(look(&mut r, 2), None);
            assert_eq!(r.gate(), Reading::OffConsole);
            r.note(Note::ScreenLocked);
            r.note(Note::OnConsole);
            assert_eq!(look(&mut r, 3), Some(Reading::ScreenLocked));
            r.observe(U, U, Desktop::Default);
            look(&mut r, 20);
            assert_eq!(r.gate(), Reading::ScreenLocked); // stale unlocked query cannot clear a new note
        }
    }
    #[test]
    fn observed_returns_only_clear_the_matching_latch() {
        let mut r = Reader::default();
        r.observe(O, L, Desktop::Secure);
        r.note(Note::OffConsole);
        r.note(Note::ScreenLocked);
        look(&mut r, 0);
        r.observe(O, U, Desktop::Secure);
        assert!(!r.witnesses.screen_note);
        assert!(r.witnesses.console_note);
        assert_eq!(look(&mut r, 1), None);
        assert_eq!(r.gate(), Reading::OffConsole);
        r.note(Note::ScreenLocked);
        r.observe(U, U, Desktop::Secure);
        assert!(!r.witnesses.console_note);
        assert!(r.witnesses.screen_note);
        assert_eq!(look(&mut r, 2), Some(Reading::ScreenLocked));
    }
    #[test]
    fn winlogon_never_settles_a_lock_and_resets_the_default_timer() {
        for locked in [Reading::ScreenLocked, Reading::OffConsole] {
            let mut r = Reader::default();
            r.observe(
                if locked == Reading::OffConsole { O } else { U },
                L,
                Desktop::Secure,
            );
            look(&mut r, 0);
            r.observe(U, U, Desktop::Secure);
            look(&mut r, 1);
            look(&mut r, 20);
            assert_eq!(r.gate(), locked);
            r.observe(U, U, Desktop::Default);
            look(&mut r, 21);
            r.observe(U, U, Desktop::Secure);
            look(&mut r, 22);
            r.observe(U, U, Desktop::Default);
            assert_eq!(look(&mut r, 23), None);
            assert_eq!(look(&mut r, 24), None);
            assert_eq!(look(&mut r, 25), Some(Reading::Unlocked));
        }
    }
    #[test]
    fn unread_witnesses_wait_but_unreadable_witnesses_establish_a_lock() {
        let mut r = Reader::default();
        assert_eq!(look(&mut r, 0), None);
        r.observe(U, Witness::NotRead, Desktop::Default);
        assert_eq!(look(&mut r, 1), None);
        r.observe(U, U, Desktop::Default);
        assert_eq!(look(&mut r, 2), Some(Reading::Unlocked));
        let mut r = Reader::default();
        r.observe(Witness::Unreadable, U, Desktop::Default);
        assert_eq!(look(&mut r, 0), Some(Reading::OffConsole));
        r.observe(U, U, Desktop::Default);
        assert_eq!(look(&mut r, 1), None);
        assert_eq!(look(&mut r, 3), Some(Reading::Unlocked));
    }
    #[test]
    fn capture_retries_quickly_right_after_a_gate_change() {
        let t = std::time::Instant::now();
        let normal = std::time::Duration::from_secs(2);
        let until = t + FAST_RETRY_WINDOW;
        assert_eq!(capture_retry(t, until, normal), FAST_RETRY);
        assert_eq!(capture_retry(until, until, normal), normal);
        assert_eq!(capture_retry(t, t, normal), normal);
        let short = std::time::Duration::from_millis(25);
        assert_eq!(capture_retry(t, until, short), short);
    }
}

pub trait WindowListGate {
    fn gated(self, r: Reading) -> Self;
}
impl WindowListGate for crate::payloads::WindowList {
    fn gated(mut self, r: crate::lock_policy::Reading) -> Self {
        if r.locked() {
            self.windows.clear();
            self.active = StreamSource::Desktop {};
            self.clipboard = None;
            self.desktop_displays = None;
            self.desktop_display = None;
            self.desktop_display_names = None;
            self.locked = Some(true);
            self.off_console = (r == crate::lock_policy::Reading::OffConsole).then_some(true);
        }
        self
    }
}
