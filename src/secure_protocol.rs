//! Private service/helper protocol. Binary, big endian, bounded before allocation.
use anyhow::{Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const MAX_FRAME: usize = 1920 * 1200 * 4 + 64;
pub const MAX_INPUTS: usize = 512;
pub const AUTH: u8 = 1;
pub const POLL: u8 = 2;
pub const INPUT: u8 = 3;
pub const RELEASE: u8 = 4;
pub const ACK: u8 = 5;
pub const FRAME: u8 = 6;
pub const EMPTY: u8 = 7;
pub const UNAVAILABLE: u8 = 8;
pub const MAX_UNAVAILABLE_REASON: usize = 256;
// A verified LockApp is still settling; clear the old picture without a warning.
pub const SETTLING: u8 = 9;
// Original device input was discarded on Default; forget host translator state too.
pub const DEFAULT_INPUT: u8 = 10;
// Keep a text request below one native batch, including temporary modifier ups.
pub const MAX_TEXT_BYTES: usize = 192;
/// Diagnostic text only: callers must use static checks or capture API errors,
/// never pixels, authentication material, window titles, or client input.
/// Wire format: UNAVAILABLE, u16 byte length (big endian), UTF-8 reason.
pub fn unavailable(reason: &str) -> Vec<u8> {
    let mut text = String::with_capacity(MAX_UNAVAILABLE_REASON);
    for c in reason.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if text.len() + c.len_utf8() > MAX_UNAVAILABLE_REASON {
            break;
        }
        text.push(c);
    }
    let mut bytes = vec![UNAVAILABLE];
    if !text.is_empty() {
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    bytes
}
/// Accept the legacy bare status; extended replies must be exact and bounded.
pub fn unavailable_reason(bytes: &[u8]) -> Result<Option<&str>> {
    ensure!(bytes.first() == Some(&UNAVAILABLE), "expected unavailable");
    if bytes.len() == 1 {
        return Ok(None);
    }
    ensure!(
        (4..=3 + MAX_UNAVAILABLE_REASON).contains(&bytes.len()),
        "unavailable reply size"
    );
    let len = u16::from_be_bytes([bytes[1], bytes[2]]) as usize;
    ensure!(
        (1..=MAX_UNAVAILABLE_REASON).contains(&len) && bytes.len() == 3 + len,
        "unavailable reason length"
    );
    let text = std::str::from_utf8(&bytes[3..])?;
    ensure!(
        !text.chars().any(char::is_control),
        "unavailable reason control character"
    );
    Ok(Some(text))
}
pub struct QueuedInput {
    pub key_mode: crate::input_policy::KeyMode,
    pub session: usize,
    pub event: crate::payloads::InputEvent,
    pub gate: crate::lock_policy::Snapshot,
}
/// Only deliberate presses/text may request the one-Space curtain dismissal.
pub fn dismisses_lock_app(event: &crate::payloads::InputEvent) -> bool {
    use crate::payloads::{InputEvent as E, PointerAction as P};
    matches!(
        event,
        E::Key { down: true, .. }
            | E::Text { .. }
            | E::Pointer {
                action: P::LeftDown | P::RightDown,
                ..
            }
    )
}
impl QueuedInput {
    fn moving(&self) -> bool {
        matches!(
            self.event,
            crate::payloads::InputEvent::Pointer {
                action: crate::payloads::PointerAction::Move,
                ..
            }
        )
    }
}
#[derive(Default)]
pub struct InputQueue(std::collections::VecDeque<QueuedInput>);
impl InputQueue {
    pub fn push(&mut self, input: QueuedInput) -> bool {
        if matches!(&input.event, crate::payloads::InputEvent::Text { text } if text.len() > MAX_TEXT_BYTES)
        {
            return false;
        }
        if input.moving()
            && self.0.back().is_some_and(|last| {
                last.moving() && last.session == input.session && last.gate == input.gate
            })
        {
            *self.0.back_mut().unwrap() = input;
            return true;
        }
        if self.0.len() >= 1024 {
            // Pointer pressure may discard pointer positions, never key/button events.
            self.0.retain(|v| !v.moving());
            if self.0.len() >= 1024 {
                return false;
            }
        }
        self.0.push_back(input);
        true
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn pop(&mut self) -> Option<QueuedInput> {
        self.0.pop_front()
    }
    pub fn clear(&mut self, session: usize) {
        self.0.retain(|v| session != 0 && v.session != session);
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Rect {
    pub fn intersects(self, other: Self) -> bool {
        self.left < self.right
            && self.top < self.bottom
            && other.left < other.right
            && other.top < other.bottom
            && self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
    pub fn valid(self) -> bool {
        self.right > self.left
            && self.bottom > self.top
            && i64::from(self.right) - i64::from(self.left) <= 32768
            && i64::from(self.bottom) - i64::from(self.top) <= 32768
    }
    pub fn point(self, x: f64, y: f64) -> (i32, i32) {
        let axis = |a: i32, b: i32, v: f64| {
            (f64::from(a) + if v.is_finite() { v.clamp(0., 1.) } else { 0. } * f64::from(b - a - 1))
                .round() as i32
        };
        (
            axis(self.left, self.right, x),
            axis(self.top, self.bottom, y),
        )
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeInput {
    Key {
        vk: u16,
        scan: u16,
        flags: u32,
    },
    Mouse {
        x: i32,
        y: i32,
        flags: u32,
        data: i32,
    },
}
impl NativeInput {
    pub fn valid(&self) -> bool {
        match self {
            Self::Key { vk, scan, flags } => match *flags {
                4 | 6 => *vk == 0,
                8..=11 => *vk == 0 && (1..=255).contains(scan),
                0..=3 => (1..=255).contains(vk),
                _ => false,
            },
            // MOVE, left/right down/up, wheel/hwheel; virtual absolute flags
            // are supplied by the helper, never trusted from a client.
            Self::Mouse { flags, .. } => matches!(*flags, 1 | 2 | 4 | 8 | 16 | 0x800 | 0x1000),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Auth([u8; 32]),
    Poll {
        width: u32,
        height: u32,
        force: bool,
    },
    Input {
        session: u64,
        dismiss: bool,
        events: Vec<NativeInput>,
    },
    Release(u64),
}
fn u32_at(b: &[u8], n: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        b.get(n..n + 4)
            .ok_or_else(|| anyhow::anyhow!("short secure frame"))?
            .try_into()?,
    ))
}
fn u64_at(b: &[u8], n: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(
        b.get(n..n + 8)
            .ok_or_else(|| anyhow::anyhow!("short secure frame"))?
            .try_into()?,
    ))
}
impl Request {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Auth(t) => [vec![AUTH], t.to_vec()].concat(),
            Self::Poll {
                width,
                height,
                force,
            } => [
                vec![POLL],
                width.to_be_bytes().to_vec(),
                height.to_be_bytes().to_vec(),
                vec![u8::from(*force)],
            ]
            .concat(),
            Self::Release(s) => [vec![RELEASE], s.to_be_bytes().to_vec()].concat(),
            Self::Input {
                session,
                dismiss,
                events,
            } => {
                let mut b = vec![INPUT];
                b.extend(session.to_be_bytes());
                b.push(u8::from(*dismiss));
                b.extend((events.len() as u32).to_be_bytes());
                for event in events {
                    match event {
                        NativeInput::Key { vk, scan, flags } => {
                            b.push(1);
                            b.extend(vk.to_be_bytes());
                            b.extend(scan.to_be_bytes());
                            b.extend(flags.to_be_bytes());
                        }
                        NativeInput::Mouse { x, y, flags, data } => {
                            b.push(2);
                            b.extend(x.to_be_bytes());
                            b.extend(y.to_be_bytes());
                            b.extend(flags.to_be_bytes());
                            b.extend(data.to_be_bytes());
                        }
                    }
                }
                b
            }
        }
    }
    pub fn parse(b: &[u8]) -> Result<Self> {
        ensure!(
            !b.is_empty() && b.len() <= 14 + MAX_INPUTS * 17,
            "secure request size"
        );
        Ok(match b[0] {
            AUTH => {
                ensure!(b.len() == 33, "auth length");
                Self::Auth(b[1..].try_into()?)
            }
            POLL => {
                ensure!(b.len() == 10 && b[9] <= 1, "poll length");
                let (width, height) = (u32_at(b, 1)?, u32_at(b, 5)?);
                ensure!(
                    (160..=1920).contains(&width) && (128..=1200).contains(&height),
                    "secure size bounds"
                );
                Self::Poll {
                    width,
                    height,
                    force: b[9] == 1,
                }
            }
            RELEASE => {
                ensure!(b.len() == 9, "release length");
                Self::Release(u64_at(b, 1)?)
            }
            INPUT => {
                let session = u64_at(b, 1)?;
                ensure!(b.get(9).is_some_and(|v| *v <= 1), "invalid dismissal flag");
                let dismiss = b[9] == 1;
                let count = u32_at(b, 10)? as usize;
                ensure!(
                    (1..=MAX_INPUTS).contains(&count),
                    "empty or too many inputs"
                );
                let mut events = Vec::with_capacity(count);
                let mut n = 14;
                for _ in 0..count {
                    let event = match b.get(n) {
                        Some(1) => {
                            let v = u32_at(b, n + 1)?;
                            let flags = u32_at(b, n + 5)?;
                            n += 9;
                            NativeInput::Key {
                                vk: (v >> 16) as u16,
                                scan: v as u16,
                                flags,
                            }
                        }
                        Some(2) => {
                            let x = u32_at(b, n + 1)? as i32;
                            let y = u32_at(b, n + 5)? as i32;
                            let flags = u32_at(b, n + 9)?;
                            let data = u32_at(b, n + 13)? as i32;
                            n += 17;
                            NativeInput::Mouse { x, y, flags, data }
                        }
                        _ => anyhow::bail!("invalid secure input type"),
                    };
                    ensure!(event.valid(), "invalid secure input flags");
                    events.push(event);
                }
                ensure!(n == b.len(), "input trailing bytes");
                Self::Input {
                    session,
                    dismiss,
                    events,
                }
            }
            _ => anyhow::bail!("invalid secure request"),
        })
    }
}
#[derive(Clone, Debug)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rect: Rect,
    pub bgra: Vec<u8>,
}
impl Pixels {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![FRAME];
        for v in [
            self.width,
            self.height,
            self.rect.left as u32,
            self.rect.top as u32,
            self.rect.right as u32,
            self.rect.bottom as u32,
        ] {
            b.extend(v.to_be_bytes());
        }
        b.extend(&self.bgra);
        b
    }
    pub fn parse(b: &[u8]) -> Result<Self> {
        ensure!(b.first() == Some(&FRAME), "expected secure pixels");
        let width = u32_at(b, 1)?;
        let height = u32_at(b, 5)?;
        ensure!(
            (160..=1920).contains(&width) && (128..=1200).contains(&height),
            "secure frame dimensions"
        );
        let rect = Rect {
            left: u32_at(b, 9)? as i32,
            top: u32_at(b, 13)? as i32,
            right: u32_at(b, 17)? as i32,
            bottom: u32_at(b, 21)? as i32,
        };
        ensure!(
            rect.valid() && b.len() == 25 + (width * height * 4) as usize,
            "secure pixels length/rectangle"
        );
        Ok(Self {
            width,
            height,
            rect,
            bgra: b[25..].to_vec(),
        })
    }
}
pub async fn read(r: &mut (impl AsyncRead + Unpin), cap: usize) -> Result<Vec<u8>> {
    let n = r.read_u32().await? as usize;
    ensure!(
        n > 0 && n <= cap.min(MAX_FRAME),
        "secure frame too large or empty"
    );
    let mut b = vec![0; n];
    r.read_exact(&mut b).await?;
    Ok(b)
}
pub async fn write(w: &mut (impl AsyncWrite + Unpin), b: &[u8]) -> Result<()> {
    ensure!(!b.is_empty() && b.len() <= MAX_FRAME, "secure frame size");
    w.write_u32(b.len() as u32).await?;
    w.write_all(b).await?;
    Ok(())
}
pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w.clamp(160, 1920) as f64 / w.max(1) as f64)
        .min(max_h.clamp(128, 1200) as f64 / h.max(1) as f64)
        .min(1.);
    (
        ((w as f64 * scale) as u32 & !1).max(160),
        ((h as f64 * scale) as u32 & !1).max(128),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_reason_roundtrips_and_bounds_utf8_error_chains() {
        assert_eq!(unavailable_reason(&[UNAVAILABLE]).unwrap(), None);
        assert_eq!(unavailable(""), [UNAVAILABLE]);
        let error =
            anyhow::anyhow!("DXGI_ERROR_UNSUPPORTED (0x887A0004)").context("DuplicateOutput");
        let reason = format!("{error:#}");
        assert_eq!(
            unavailable_reason(&unavailable(&reason)).unwrap(),
            Some(reason.as_str())
        );
        for (reason, expected) in [
            ("x".repeat(256), "x".repeat(256)),
            ("x".repeat(257), "x".repeat(256)),
            (
                format!("{}éz", "x".repeat(254)),
                format!("{}é", "x".repeat(254)),
            ),
            (format!("{}éz", "x".repeat(255)), "x".repeat(255)),
            ("failure\r\n\0\tcheck".into(), "failure    check".into()),
        ] {
            let bytes = unavailable(&reason);
            assert!(bytes.len() <= 3 + MAX_UNAVAILABLE_REASON);
            assert_eq!(unavailable_reason(&bytes).unwrap(), Some(expected.as_str()));
        }
    }
    #[test]
    fn unavailable_reason_rejects_malformed_or_trailing_data() {
        let bytes = unavailable("DuplicateOutput failed");
        // One byte is intentionally the valid legacy form.
        for n in (0..bytes.len()).filter(|n| *n != 1) {
            assert!(unavailable_reason(&bytes[..n]).is_err());
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(unavailable_reason(&trailing).is_err());
        for malformed in [
            vec![EMPTY],
            vec![UNAVAILABLE, 0, 0],
            vec![UNAVAILABLE, 0, 1, 0xff],
            vec![UNAVAILABLE, 0, 1, b'\n'],
            vec![UNAVAILABLE, 0, 2, b'x'],
            vec![UNAVAILABLE, 0xff, 0xff, b'x'],
            [vec![UNAVAILABLE, 1, 1], vec![b'x'; 257]].concat(),
        ] {
            assert!(unavailable_reason(&malformed).is_err());
        }
    }
    #[test]
    fn only_explicit_presses_and_text_request_dismissal() {
        use crate::payloads::{InputEvent as E, PointerAction as P, ScrollPhase};
        for down in [false, true] {
            assert_eq!(
                dismisses_lock_app(&E::Key {
                    hid_usage: 4,
                    down,
                    modifiers: 0,
                }),
                down
            );
        }
        assert!(dismisses_lock_app(&E::Text {
            text: "hello".into()
        }));
        for (action, expected) in [
            (P::Move, false),
            (P::LeftDown, true),
            (P::RightDown, true),
            (P::LeftUp, false),
            (P::RightUp, false),
        ] {
            assert_eq!(
                dismisses_lock_app(&E::Pointer {
                    action,
                    x: 0.5,
                    y: 0.5
                }),
                expected
            );
        }
        assert!(!dismisses_lock_app(&E::Scroll {
            x: 0.,
            y: 0.,
            dx: 1.,
            dy: 1.
        }));
        for phase in [
            ScrollPhase::Began,
            ScrollPhase::Ended,
            ScrollPhase::MomentumBegan,
            ScrollPhase::MomentumEnded,
        ] {
            assert!(!dismisses_lock_app(&E::ScrollGesture {
                phase,
                x: 0.,
                y: 0.
            }));
        }
    }
    #[test]
    fn input_requires_nonempty_events_and_a_boolean_dismissal_signal() {
        let event = NativeInput::Key {
            vk: 13,
            scan: 0,
            flags: 0,
        };
        for dismiss in [false, true] {
            let request = Request::Input {
                session: 1,
                dismiss,
                events: vec![event.clone()],
            };
            let mut bytes = request.encode();
            assert_eq!(Request::parse(&bytes).unwrap(), request);
            bytes[9] = 2;
            assert!(Request::parse(&bytes).is_err());
            let empty = Request::Input {
                session: 1,
                dismiss,
                events: vec![],
            };
            assert!(Request::parse(&empty.encode()).is_err());
        }
    }
    #[test]
    fn overlay_intersection_includes_secondary_monitors_but_not_touching_edges() {
        let primary = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let secondary = Rect {
            left: -1920,
            right: 0,
            ..primary
        };
        for (overlay, expected) in [
            (
                Rect {
                    left: 50,
                    right: 50,
                    ..primary
                },
                false,
            ),
            (
                Rect {
                    top: 50,
                    bottom: 50,
                    ..primary
                },
                false,
            ),
            (
                Rect {
                    left: 100,
                    right: 50,
                    ..primary
                },
                false,
            ),
            (
                Rect {
                    left: -100,
                    top: 10,
                    right: -10,
                    bottom: 100,
                },
                true,
            ),
            (
                Rect {
                    left: 1919,
                    top: 1079,
                    right: 2000,
                    bottom: 1200,
                },
                true,
            ),
            (
                Rect {
                    left: 1920,
                    top: 10,
                    right: 2000,
                    bottom: 100,
                },
                false,
            ),
            (
                Rect {
                    left: -2000,
                    top: -100,
                    right: -1920,
                    bottom: 0,
                },
                false,
            ),
            (
                Rect {
                    left: 0,
                    top: 1080,
                    right: 100,
                    bottom: 1200,
                },
                false,
            ),
        ] {
            assert_eq!(
                [primary, secondary].iter().any(|m| overlay.intersects(*m)),
                expected
            );
            assert_eq!(
                [primary, secondary].iter().any(|m| m.intersects(overlay)),
                expected
            );
        }
    }
    #[tokio::test]
    async fn binary_bounds_truncation_and_roundtrips() {
        let requests = [
            Request::Auth([7; 32]),
            Request::Poll {
                width: 1920,
                height: 1200,
                force: true,
            },
            Request::Release(7),
            Request::Input {
                session: 7,
                dismiss: true,
                events: vec![
                    NativeInput::Key {
                        vk: 13,
                        scan: 28,
                        flags: 0,
                    },
                    NativeInput::Mouse {
                        x: -100,
                        y: 20,
                        flags: 2,
                        data: 0,
                    },
                ],
            },
        ];
        for r in requests {
            let bytes = r.encode();
            assert_eq!(Request::parse(&bytes).unwrap(), r);
            for n in 0..bytes.len() {
                assert!(Request::parse(&bytes[..n]).is_err());
            }
            let mut extra = bytes.clone();
            extra.push(0);
            assert!(Request::parse(&extra).is_err());
        }
        for n in [0, MAX_FRAME + 1, u32::MAX as usize] {
            let b = (n as u32).to_be_bytes();
            assert!(read(&mut b.as_slice(), MAX_FRAME).await.is_err());
        }
        assert!(
            Request::parse(
                &Request::Poll {
                    width: u32::MAX,
                    height: 1200,
                    force: false
                }
                .encode()
            )
            .is_err()
        );
        assert!(
            Request::parse(
                &Request::Input {
                    session: 1,
                    dismiss: false,
                    events: vec![
                        NativeInput::Key {
                            vk: 1,
                            scan: 0,
                            flags: 0
                        };
                        513
                    ]
                }
                .encode()
            )
            .is_err()
        );
        assert!(
            Request::parse(
                &Request::Input {
                    session: 1,
                    dismiss: false,
                    events: vec![NativeInput::Mouse {
                        x: 0,
                        y: 0,
                        flags: u32::MAX,
                        data: 0
                    }]
                }
                .encode()
            )
            .is_err()
        );
        let pixels = Pixels {
            width: 160,
            height: 128,
            rect: Rect {
                left: -160,
                top: 0,
                right: 0,
                bottom: 128,
            },
            bgra: vec![0; 160 * 128 * 4],
        };
        assert_eq!(Pixels::parse(&pixels.encode()).unwrap().rect, pixels.rect);
        let mut b = pixels.encode();
        b.pop();
        assert!(Pixels::parse(&b).is_err());
        assert_eq!(pixels.rect.point(1., 0.), (-1, 0));
        assert_eq!(fit_size(3840, 2160, 1920, 1200), (1920, 1080));
    }
}

/// Per-device input state, shared by the pure tests and Windows host bridge.
/// The helper separately owns only inputs that SendInput actually accepted.
#[derive(Default)]
pub struct Translator {
    key_mode: crate::input_policy::KeyMode,
    keys: std::collections::BTreeMap<u16, u16>,
    scroll_x: f64,
    scroll_y: f64,
}
impl Translator {
    pub fn new(key_mode: crate::input_policy::KeyMode) -> Self {
        Self {
            key_mode,
            ..Self::default()
        }
    }
    pub fn translate(
        &mut self,
        event: &crate::payloads::InputEvent,
        rect: Rect,
        key: impl Fn(u16, bool) -> NativeInput,
    ) -> Vec<NativeInput> {
        use crate::input_policy::{
            held_modifier, hid_for_mode, is_modifier, modifier_keys, scroll_delta,
        };
        use crate::payloads::{InputEvent as E, PointerAction as P};
        match event {
            E::Key {
                hid_usage,
                down,
                modifiers,
            } => {
                let Some(vk) = hid_for_mode(*hid_usage, self.key_mode) else {
                    return vec![];
                };
                if !down && !self.keys.contains_key(hid_usage) {
                    return vec![];
                }
                let mut temporary = vec![];
                if *down && !is_modifier(vk) {
                    for (bit, m) in modifier_keys(self.key_mode) {
                        if modifiers & (1 << bit) != 0
                            && !held_modifier(&self.keys, m)
                            && !temporary.contains(&m)
                        {
                            temporary.push(m);
                        }
                    }
                }
                let mut out: Vec<_> = temporary.iter().map(|v| key(*v, true)).collect();
                let another = self
                    .keys
                    .iter()
                    .any(|(usage, held)| usage != hid_usage && *held == vk);
                if !another || (*down && !is_modifier(vk)) {
                    out.push(key(vk, *down));
                }
                if *down {
                    self.keys.insert(*hid_usage, vk);
                } else {
                    self.keys.remove(hid_usage);
                }
                out.extend(temporary.iter().rev().map(|v| key(*v, false)));
                out
            }
            E::Text { text } => {
                if text.len() > MAX_TEXT_BYTES {
                    return vec![];
                }
                let modifiers: std::collections::BTreeSet<_> = self
                    .keys
                    .values()
                    .copied()
                    .filter(|v| is_modifier(*v))
                    .collect();
                self.keys.retain(|_, vk| !is_modifier(*vk));
                let mut out: Vec<_> = modifiers.into_iter().map(|v| key(v, false)).collect();
                for unit in text
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .encode_utf16()
                {
                    if (8..=10).contains(&unit) {
                        let vk = if unit == 10 { 13 } else { unit };
                        out.extend([key(vk, true), key(vk, false)]);
                    } else {
                        out.extend([
                            NativeInput::Key {
                                vk: 0,
                                scan: unit,
                                flags: 4,
                            },
                            NativeInput::Key {
                                vk: 0,
                                scan: unit,
                                flags: 6,
                            },
                        ]);
                    }
                }
                out
            }
            E::Pointer { action, x, y } => {
                let (x, y) = rect.point(*x, *y);
                let mut out = vec![NativeInput::Mouse {
                    x,
                    y,
                    flags: 1,
                    data: 0,
                }];
                let flags = match action {
                    P::Move => return out,
                    P::LeftDown => 2,
                    P::LeftUp => 4,
                    P::RightDown => 8,
                    P::RightUp => 16,
                };
                out.push(NativeInput::Mouse {
                    x: 0,
                    y: 0,
                    flags,
                    data: 0,
                });
                out
            }
            E::Scroll { x, y, dx, dy } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return vec![];
                }
                let (x, y) = rect.point(*x, *y);
                let mut out = vec![NativeInput::Mouse {
                    x,
                    y,
                    flags: 1,
                    data: 0,
                }];
                for (data, flags) in [
                    (
                        scroll_delta(&mut self.scroll_x, -*dx, rect.right - rect.left),
                        0x1000,
                    ),
                    (
                        scroll_delta(&mut self.scroll_y, *dy, rect.bottom - rect.top),
                        0x800,
                    ),
                ] {
                    if data != 0 {
                        out.push(NativeInput::Mouse {
                            x: 0,
                            y: 0,
                            flags,
                            data,
                        });
                    }
                }
                out
            }
            E::ScrollGesture {
                phase: crate::payloads::ScrollPhase::Began,
                ..
            } => {
                self.scroll_x = 0.;
                self.scroll_y = 0.;
                vec![]
            }
            E::ScrollGesture { .. } => vec![],
        }
    }
}
#[cfg(test)]
mod translator_tests {
    use super::*;
    use crate::payloads::InputEvent as E;
    fn key(vk: u16, down: bool) -> NativeInput {
        NativeInput::Key {
            vk,
            scan: 0,
            flags: if down { 0 } else { 2 },
        }
    }
    const RECT: Rect = Rect {
        left: -1920,
        top: -100,
        right: 0,
        bottom: 980,
    };
    #[test]
    fn modifiers_owned_releases_and_unicode_surrogates() {
        let mut t = Translator::default();
        assert!(
            t.translate(
                &E::Key {
                    hid_usage: 4,
                    down: false,
                    modifiers: 0
                },
                RECT,
                key
            )
            .is_empty()
        );
        assert_eq!(
            t.translate(
                &E::Key {
                    hid_usage: 0xe0,
                    down: true,
                    modifiers: 0
                },
                RECT,
                key
            ),
            vec![key(0xa2, true)]
        );
        // Cmd and Ctrl both map to Ctrl; one usage releasing may not release the other.
        assert!(
            t.translate(
                &E::Key {
                    hid_usage: 0xe3,
                    down: true,
                    modifiers: 0
                },
                RECT,
                key
            )
            .is_empty()
        );
        assert!(
            t.translate(
                &E::Key {
                    hid_usage: 0xe3,
                    down: false,
                    modifiers: 0
                },
                RECT,
                key
            )
            .is_empty()
        );
        assert_eq!(
            t.translate(
                &E::Key {
                    hid_usage: 4,
                    down: true,
                    modifiers: 1 << 18
                },
                RECT,
                key
            ),
            vec![key(65, true)]
        );
        let text = t.translate(
            &E::Text {
                text: "😀\r\n".into(),
            },
            RECT,
            key,
        );
        assert_eq!(text[0], key(0xa2, false));
        assert_eq!(
            &text[1..5],
            &[
                NativeInput::Key {
                    vk: 0,
                    scan: 0xd83d,
                    flags: 4
                },
                NativeInput::Key {
                    vk: 0,
                    scan: 0xd83d,
                    flags: 6
                },
                NativeInput::Key {
                    vk: 0,
                    scan: 0xde00,
                    flags: 4
                },
                NativeInput::Key {
                    vk: 0,
                    scan: 0xde00,
                    flags: 6
                }
            ]
        );
        assert_eq!(&text[5..], &[key(13, true), key(13, false)]);
        assert!(
            t.translate(
                &E::Key {
                    hid_usage: 0xe0,
                    down: false,
                    modifiers: 0
                },
                RECT,
                key
            )
            .is_empty()
        );
    }
    #[test]
    fn coordinate_and_scroll_bounds() {
        let mut t = Translator::default();
        let e = E::Pointer {
            action: crate::payloads::PointerAction::LeftDown,
            x: 1.,
            y: 1.,
        };
        assert_eq!(
            t.translate(&e, RECT, key),
            vec![
                NativeInput::Mouse {
                    x: -1,
                    y: 979,
                    flags: 1,
                    data: 0
                },
                NativeInput::Mouse {
                    x: 0,
                    y: 0,
                    flags: 2,
                    data: 0
                }
            ]
        );
        assert_eq!(RECT.point(f64::NAN, -5.), (-1920, -100));
        assert!(
            t.translate(
                &E::Scroll {
                    x: 0.,
                    y: 0.,
                    dx: f64::INFINITY,
                    dy: 1.
                },
                RECT,
                key
            )
            .is_empty()
        );
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use crate::{
        lock_policy::{Reading, Snapshot},
        payloads::{InputEvent, PointerAction},
    };
    fn item(session: usize, event: InputEvent) -> QueuedInput {
        QueuedInput {
            key_mode: crate::input_policy::KeyMode::Alias,
            session,
            event,
            gate: Snapshot {
                reading: Reading::ScreenLocked,
                epoch: 1,
            },
        }
    }
    fn move_to(session: usize, x: f64) -> QueuedInput {
        item(
            session,
            InputEvent::Pointer {
                action: PointerAction::Move,
                x,
                y: 0.,
            },
        )
    }
    fn key(down: bool) -> QueuedInput {
        item(
            1,
            InputEvent::Key {
                hid_usage: 4,
                down,
                modifiers: 0,
            },
        )
    }
    #[test]
    fn move_flood_keeps_key_and_button_order() {
        let mut q = InputQueue::default();
        assert!(q.push(key(true)));
        for x in 0..5000 {
            assert!(q.push(move_to(1, x as f64)));
        }
        assert!(q.push(key(false)));
        assert!(q.push(item(
            1,
            InputEvent::Pointer {
                action: PointerAction::LeftDown,
                x: 0.,
                y: 0.
            }
        )));
        // Alternating devices defeat adjacency coalescing and exercise move eviction.
        for x in 0..5000 {
            assert!(q.push(move_to(1 + x % 2, x as f64)));
        }
        assert!(q.push(item(
            1,
            InputEvent::Pointer {
                action: PointerAction::LeftUp,
                x: 0.,
                y: 0.
            }
        )));
        let mut reliable = vec![];
        while let Some(v) = q.pop() {
            if !v.moving() {
                reliable.push(v.event);
            }
        }
        assert_eq!(reliable.len(), 4);
        assert!(matches!(reliable[0], InputEvent::Key { down: true, .. }));
        assert!(matches!(reliable[1], InputEvent::Key { down: false, .. }));
        assert!(matches!(
            reliable[2],
            InputEvent::Pointer {
                action: PointerAction::LeftDown,
                ..
            }
        ));
        assert!(matches!(
            reliable[3],
            InputEvent::Pointer {
                action: PointerAction::LeftUp,
                ..
            }
        ));
    }
    #[test]
    fn coalescing_respects_session_epoch_and_key_barriers() {
        let mut q = InputQueue::default();
        q.push(move_to(1, 1.));
        q.push(move_to(1, 2.));
        q.push(key(true));
        q.push(move_to(1, 3.));
        q.push(move_to(2, 4.));
        let mut next = move_to(2, 5.);
        next.gate.epoch += 1;
        q.push(next);
        let mut events = vec![];
        while let Some(v) = q.pop() {
            events.push(v);
        }
        assert_eq!(events.len(), 5);
        assert!(matches!(events[0].event, InputEvent::Pointer { x: 2., .. }));
        assert!(matches!(
            events[1].event,
            InputEvent::Key { down: true, .. }
        ));
        assert_ne!(events[3].gate, events[4].gate);
    }
    #[test]
    fn disconnect_only_discards_that_devices_queue_and_text_is_bounded() {
        let mut q = InputQueue::default();
        q.push(key(true));
        q.push(move_to(2, 1.));
        q.push(key(false));
        q.clear(1);
        assert_eq!(q.pop().unwrap().session, 2);
        assert!(q.is_empty());
        assert!(!q.push(item(
            1,
            InputEvent::Text {
                text: "x".repeat(MAX_TEXT_BYTES + 1)
            }
        )));
        assert!(q.is_empty());
    }
}

#[cfg(test)]
mod key_mode_tests {
    use super::*;
    use crate::{input_policy::KeyMode, payloads::InputEvent};
    fn key(vk: u16, down: bool) -> NativeInput {
        NativeInput::Key {
            vk: vk & 0xff,
            scan: 0,
            flags: u32::from(vk & 0x100 != 0) | if down { 0 } else { 2 },
        }
    }
    #[test]
    fn secure_command_flags_gui_ownership_and_text_release() {
        let rect = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        for (mode, left, right) in [
            (KeyMode::Alias, 0xa2, 0x1a3),
            (KeyMode::Exact, 0x15b, 0x15c),
        ] {
            let mut translator = Translator::new(mode);
            let event = |hid_usage, down, modifiers| InputEvent::Key {
                hid_usage,
                down,
                modifiers,
            };
            assert_eq!(
                translator.translate(&event(6, true, 1 << 20), rect, key),
                vec![key(left, true), key(0x43, true), key(left, false)]
            );
            assert_eq!(
                translator.translate(&event(6, false, 1 << 20), rect, key),
                vec![key(0x43, false)]
            );
            for (usage, vk) in [(0xe3, left), (0xe7, right)] {
                assert_eq!(
                    translator.translate(&event(usage, true, 0), rect, key),
                    vec![key(vk, true)]
                );
                // A held GUI key owns the Command modifier, so no temporary duplicate.
                assert_eq!(
                    translator.translate(&event(6, true, 1 << 20), rect, key),
                    vec![key(0x43, true)]
                );
                translator.translate(&event(6, false, 0), rect, key);
                assert_eq!(
                    translator.translate(&event(usage, false, 0), rect, key),
                    vec![key(vk, false)]
                );
            }
            translator.translate(&event(0xe3, true, 0), rect, key);
            let text = translator.translate(&InputEvent::Text { text: "a".into() }, rect, key);
            assert_eq!(text.first(), Some(&key(left, false)));
            assert!(
                translator
                    .translate(&event(0xe3, false, 0), rect, key)
                    .is_empty()
            );
        }
    }
}
