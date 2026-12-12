//! Platform-neutral geometry and physical-key lifetime policy for the Win32 frontend.
use crate::keymap::{self, HostOs, KeyMode};
use sill_core::payloads::InputEvent;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
impl FrameRect {
    pub fn layout(view: [u32; 2], frame: [u32; 2], fit: bool) -> Self {
        if view.contains(&0) || frame.contains(&0) {
            return Self::default();
        }
        let scale = if fit {
            (view[0] as f64 / frame[0] as f64).min(view[1] as f64 / frame[1] as f64)
        } else {
            1.
        };
        let width = (frame[0] as f64 * scale).round().max(1.);
        let height = (frame[1] as f64 * scale).round().max(1.);
        Self {
            x: ((view[0] as f64 - width) / 2.).floor(),
            y: ((view[1] as f64 - height) / 2.).floor(),
            width,
            height,
        }
    }
    pub fn fractions(self, x: f64, y: f64) -> Option<[f64; 2]> {
        if self.width <= 0.
            || self.height <= 0.
            || x < self.x
            || y < self.y
            || x >= self.x + self.width
            || y >= self.y + self.height
        {
            return None;
        }
        Some([(x - self.x) / self.width, (y - self.y) / self.height])
    }
    pub fn clamped(self, x: f64, y: f64) -> [f64; 2] {
        [
            ((x - self.x) / self.width.max(1.)).clamp(0., 1.),
            ((y - self.y) / self.height.max(1.)).clamp(0., 1.),
        ]
    }
}
/// Windows marks the fake left Control paired with AltGr in the scan code.
pub fn altgr_control(vk: u16, scan: u16) -> bool {
    matches!(vk, 0x11 | 0xa2) && scan & 0x200 != 0
}

#[derive(Default)]
pub struct Keyboard {
    // Physical identity -> (original VK, mapped HID). Key-up uses the down mapping.
    held: BTreeMap<(u16, bool), (u16, u16)>,
}
impl Keyboard {
    fn flags(&self) -> u64 {
        self.held
            .values()
            .fold(0, |bits, (_, u)| bits | keymap::modifier_bit(*u))
    }
    pub fn key(
        &mut self,
        vk: u16,
        scan: u16,
        extended: bool,
        down: bool,
        os: HostOs,
        mode: KeyMode,
    ) -> (Vec<InputEvent>, bool) {
        if altgr_control(vk, scan) {
            return (vec![], false);
        }
        let vk = match vk {
            0x11 => {
                if extended {
                    0xa3
                } else {
                    0xa2
                }
            }
            0x12 => {
                if extended {
                    0xa5
                } else {
                    0xa4
                }
            }
            0x10 => {
                if scan == 54 {
                    0xa1
                } else {
                    0xa0
                }
            }
            other => other,
        };
        let physical = (if scan == 0 { vk | 0x8000 } else { scan }, extended);
        let usage = if down {
            let Some(u) = keymap::usage(vk, scan, extended, os, mode) else {
                return (vec![], false);
            };
            // Only left Alt participates: Right Alt is AltGr, even on layouts whose
            // synthetic Control has no special scan marker. Never release an unsent key.
            let ctrl = self.held.values().any(|(v, _)| matches!(v, 17 | 162 | 163));
            let alt = self.held.values().any(|(v, _)| matches!(v, 18 | 164));
            if ((matches!(vk, 18 | 164) && ctrl) || (matches!(vk, 17 | 162 | 163) && alt))
                && self
                    .held
                    .values()
                    .all(|(v, _)| matches!(v, 17 | 18 | 162..=164))
            {
                return (self.release(), true);
            }
            self.held.entry(physical).or_insert((vk, u)).1
        } else {
            // Scan identifies numpad keys across NumLock/Shift/layout changes. A few
            // Windows keys change scan too (PrintScreen/SysRq and Pause/Cancel).
            let found = self
                .held
                .contains_key(&physical)
                .then_some(physical)
                .or_else(|| {
                    if scan == 0 {
                        return None;
                    }
                    let mut same_scan = self.held.keys().filter(|(s, _)| *s == scan);
                    let first = same_scan.next().copied();
                    if same_scan.next().is_none() {
                        first
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    self.held
                        .iter()
                        .find(|(_, (v, _))| {
                            *v == vk || (matches!(vk, 3 | 19) && matches!(v, 3 | 19))
                        })
                        .map(|(k, _)| *k)
                });
            let Some((_, u)) = found.and_then(|k| self.held.remove(&k)) else {
                return (vec![], false);
            };
            u
        };
        (
            vec![InputEvent::Key {
                hid_usage: usage,
                down,
                modifiers: self.flags(),
            }],
            false,
        )
    }
    pub fn release(&mut self) -> Vec<InputEvent> {
        let mut keys: Vec<_> = std::mem::take(&mut self.held)
            .into_values()
            .map(|(_, u)| u)
            .collect();
        keys.sort_by_key(|u| keymap::modifier_bit(*u) != 0);
        keys.iter()
            .enumerate()
            .map(|(i, &u)| InputEvent::Key {
                hid_usage: u,
                down: false,
                modifiers: keys[i + 1..]
                    .iter()
                    .fold(0, |m, u| m | keymap::modifier_bit(*u)),
            })
            .collect()
    }
}

/// Hook suppression policy. Every key-up follows its own key-down decision, so
/// modifiers held before capture always receive their local release.
pub struct HookKeys {
    held: [bool; 256],
    swallowed: [bool; 256],
}
impl Default for HookKeys {
    fn default() -> Self {
        Self {
            held: [false; 256],
            swallowed: [false; 256],
        }
    }
}
impl HookKeys {
    pub fn seed(&mut self, vk: u16, held: bool) {
        self.held[vk as usize] = held;
    }
    pub fn event(&mut self, vk: u16, down: bool, captured: bool) -> bool {
        let i = vk as usize;
        if i >= 256 {
            return false;
        }
        let was_held = self.held[i];
        self.held[i] = down;
        if !down {
            return std::mem::take(&mut self.swallowed[i]);
        }
        if was_held {
            return self.swallowed[i];
        }
        let any = |keys: &[usize]| keys.iter().any(|k| self.held[*k]);
        let ctrl = any(&[0x11, 0xa2, 0xa3]);
        let alt = any(&[0x12, 0xa4, 0xa5]);
        let shift = any(&[0x10, 0xa0, 0xa1]);
        let swallow = captured
            && (matches!(vk, 0x5b | 0x5c | 0x2c | 0x79 | 0x12 | 0xa4 | 0xa5)
                || (alt && matches!(vk, 9 | 27 | 32 | 0x73))
                || (ctrl && vk == 27)
                || (ctrl && matches!(vk, 0x10 | 0xa0 | 0xa1))
                || (shift && matches!(vk, 0x11 | 0xa2 | 0xa3)));
        self.swallowed[i] |= swallow;
        self.swallowed[i]
    }
}

/// Viewport dimensions are already in device points; scale is text scale, not DPI.
pub fn viewport(size: [u32; 2], dpi: f64) -> sill_core::payloads::Viewport {
    sill_core::payloads::Viewport {
        width: (size[0] as f64 / dpi).clamp(1., 16384.),
        height: (size[1] as f64 / dpi).clamp(1., 16384.),
        scale: Some(1.),
        fps: Some(60),
        local_cursor: Some(true),
    }
}
/// Where the local IME draws its composition and candidate windows, in client pixels.
/// The host reports no text caret, so the anchor is the last point the user pressed in the
/// picture (remote-frame fractions), which is where a text caret normally lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImeAnchor {
    /// Composition window origin: the left edge of the line around the anchor.
    pub x: i32,
    pub y: i32,
    /// The line the candidate list must not cover, as `[left, top, right, bottom]`.
    pub exclude: [i32; 4],
}

/// Map an anchor in remote-frame fractions through the letterboxed picture to client pixels,
/// kept inside the part of the picture the `view` (client size) shows.
/// `scale` is the window's DPI scale (2.0 at 200%); the line is 20 DIPs tall around the anchor.
/// Returns `None` while no picture is visible.
pub fn ime_anchor(view: [u32; 2], rect: FrameRect, at: [f64; 2], scale: f64) -> Option<ImeAnchor> {
    let left = rect.x.max(0.);
    let top = rect.y.max(0.);
    let right = (rect.x + rect.width).min(view[0] as f64);
    let bottom = (rect.y + rect.height).min(view[1] as f64);
    if right - left < 1. || bottom - top < 1. {
        return None;
    }
    let x = (rect.x + at[0].clamp(0., 1.) * rect.width)
        .round()
        .clamp(left, right - 1.);
    let line = (20. * scale.max(1.)).round().min(bottom - top);
    let y = (rect.y + at[1].clamp(0., 1.) * rect.height - line / 2.)
        .round()
        .clamp(top, bottom - line);
    Some(ImeAnchor {
        x: x as i32,
        y: y as i32,
        exclude: [x as i32, y as i32, x as i32 + 1, (y + line) as i32],
    })
}

/// Convert native wheel ticks to the protocol's natural content-motion sign.
pub fn wheel(delta: f64, horizontal: bool) -> [f64; 2] {
    let fraction = delta / 120. / 20.;
    if horizontal {
        [-fraction, 0.]
    } else {
        [0., fraction]
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_releases_altgr_and_exact_wire() {
        let mut k = Keyboard::default();
        let os = HostOs::Mac;
        let mode = KeyMode::Exact;
        assert!(k.key(162, 0x21d, false, true, os, mode).0.is_empty());
        assert!(!k.key(165, 56, true, true, os, mode).1);
        k.key(165, 56, true, false, os, mode);
        k.key(100, 75, false, true, os, mode);
        let up = k.key(37, 75, false, false, os, mode).0;
        assert!(matches!(
            up[0],
            InputEvent::Key {
                hid_usage: 0x5c,
                down: false,
                modifiers: 0
            }
        ));
        k.key(44, 55, true, true, os, mode);
        assert_eq!(k.key(44, 84, false, false, os, mode).0.len(), 1);
        k.key(19, 69, false, true, os, mode);
        assert_eq!(k.key(3, 70, true, false, os, mode).0.len(), 1);
        let down = k.key(162, 29, false, true, os, mode).0;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &crate::input::message(&down[0]).unwrap().payload
            )
            .unwrap(),
            serde_json::json!({"key":{"hidUsage":224,"down":true,"modifiers":1 << 18}})
        );
        let a = k.key(65, 30, false, true, os, mode).0;
        assert!(matches!(
            a[0],
            InputEvent::Key {
                hid_usage: 4,
                modifiers: keymap::CONTROL,
                ..
            }
        ));
        assert_eq!(k.release().len(), 2);
    }
    #[test]
    fn hook_releases_only_swallowed_downs() {
        let mut h = HookKeys::default();
        for vk in [0xa4, 0x5b, 0xa2, 0xa3] {
            h.seed(vk, true);
            assert!(!h.event(vk, false, true));
        }
        for vk in [0x79, 0x12, 0x5b] {
            assert!(h.event(vk, true, true));
            assert!(h.event(vk, true, false));
            assert!(h.event(vk, false, false));
            assert!(!h.event(vk, false, true));
        }
    }
    #[test]
    fn hook_tracks_both_sides_preheld_and_generic_modifiers() {
        let mut h = HookKeys::default();
        assert!(!h.event(0xa2, true, true));
        assert!(!h.event(0xa3, true, true));
        assert!(!h.event(0xa2, false, true));
        assert!(h.event(27, true, true)); // right Control still suppresses Ctrl+Esc
        assert!(h.event(27, false, true));
        assert!(!h.event(0xa3, false, true));
        assert!(!h.event(27, true, true));
        h.event(27, false, true);
        h.seed(0xa4, true);
        assert!(h.event(9, true, true)); // Alt held before capture
        assert!(h.event(9, false, true));
        assert!(!h.event(0xa4, false, true)); // local Alt sees its matching up
        assert!(!h.event(0x11, true, true));
        assert!(h.event(0xa0, true, true)); // Ctrl+Shift cannot change local layout
        assert!(h.event(0xa0, false, true));
        assert!(h.event(27, true, true)); // generic injected Control
        assert!(h.event(27, false, true));
        assert!(!h.event(0x11, false, true));
    }
    #[test]
    fn dpi_wheel_and_tiny_layout() {
        let v = viewport([1920, 1080], 2.);
        assert_eq!((v.width, v.height, v.scale), (960., 540., Some(1.)));
        assert_eq!(wheel(120., false), [0., 0.05]);
        assert_eq!(wheel(120., true), [-0.05, 0.]);
        assert_eq!(FrameRect::layout([1, 20], [3840, 1080], true).height, 1.);
    }
    #[test]
    fn ime_anchor_follows_letterbox_and_dpi() {
        // 2000x1000 client at 200%, 1920x1080 stream fitted: 1778x1000 picture, 111 px bars.
        const V: [u32; 2] = [2000, 1000];
        let r = FrameRect::layout(V, [1920, 1080], true);
        assert_eq!((r.x, r.width, r.height), (111., 1778., 1000.));
        let a = ime_anchor(V, r, [0.5, 0.5], 2.).unwrap();
        assert_eq!((a.x, a.y), (1000, 480));
        assert_eq!(a.exclude, [1000, 480, 1001, 520]);
        // The same remote point at 100% keeps its place with a 20 px line.
        let a = ime_anchor(V, r, [0.5, 0.5], 1.).unwrap();
        assert_eq!((a.x, a.y, a.exclude[3]), (1000, 490, 510));
        // Left edge of the picture, not of the window.
        assert_eq!(ime_anchor(V, r, [0., 0.5], 2.).unwrap().x, 111);
    }
    #[test]
    fn ime_anchor_stays_inside_the_picture() {
        const V: [u32; 2] = [1000, 1000];
        let r = FrameRect::layout(V, [1920, 1080], true);
        // Top bar is 218 px; a press on the first row keeps the whole line in the picture.
        let a = ime_anchor(V, r, [0., 0.], 2.).unwrap();
        assert_eq!((a.x, a.y, a.exclude[3]), (0, 218, 258));
        let a = ime_anchor(V, r, [1., 1.], 2.).unwrap();
        assert_eq!((a.x, a.y, a.exclude[3]), (999, 741, 781));
        // Out-of-range fractions clamp; no picture means no anchor.
        assert_eq!(
            ime_anchor(V, r, [2., -1.], 2.),
            ime_anchor(V, r, [1., 0.], 2.)
        );
        assert_eq!(
            ime_anchor([1000, 1000], FrameRect::default(), [0.5, 0.5], 2.),
            None
        );
    }
    #[test]
    fn ime_anchor_one_to_one_crops_with_the_picture() {
        // 1:1 mode centres a larger frame, so the picture starts left of the client.
        const V: [u32; 2] = [800, 600];
        let r = FrameRect::layout(V, [1600, 900], false);
        assert_eq!((r.x, r.y), (-400., -150.));
        // The client's top-left shows remote (400, 150); a press there keeps the line on screen.
        let a = ime_anchor(V, r, [0.25, 150. / 900.], 1.).unwrap();
        assert_eq!((a.x, a.y, a.exclude[3]), (0, 0, 20));
        // A remote point mid-client maps 1:1.
        let a = ime_anchor(V, r, [0.5, 0.5], 1.).unwrap();
        assert_eq!((a.x, a.y), (400, 290));
        // A press that is now scrolled off the right edge sticks to the visible edge.
        assert_eq!(ime_anchor(V, r, [0.9, 0.5], 1.).unwrap().x, 799);
    }
    #[test]
    fn letterbox_and_one_to_one() {
        let r = FrameRect::layout([1000, 1000], [1920, 1080], true);
        assert_eq!(r.width, 1000.);
        assert_eq!(r.height, 563.);
        assert!(r.fractions(500., 100.).is_none());
        let p = r.fractions(500., 500.).unwrap();
        assert!((p[1] - 0.5).abs() < 0.002);
        let r = FrameRect::layout([800, 600], [1600, 900], false);
        assert_eq!(r.fractions(0., 0.), Some([0.25, 150. / 900.]));
        assert_eq!(r.clamped(-1000., 2000.), [0., 1.]);
    }
    #[test]
    fn escape_chord_and_focus_release() {
        let mut k = Keyboard::default();
        k.key(162, 29, false, true, HostOs::Mac, KeyMode::MacShortcuts);
        let (v, release) = k.key(164, 56, false, true, HostOs::Mac, KeyMode::MacShortcuts);
        assert!(release);
        assert_eq!(v.len(), 1);
        assert!(k.release().is_empty());
        k.key(162, 29, false, true, HostOs::Mac, KeyMode::MacShortcuts);
        k.key(67, 46, false, true, HostOs::Mac, KeyMode::MacShortcuts);
        let v = k.release();
        assert_eq!(v.len(), 2);
        assert!(matches!(
            v[0],
            InputEvent::Key {
                hid_usage: 6,
                down: false,
                ..
            }
        ));
        assert!(matches!(
            v[1],
            InputEvent::Key {
                hid_usage: 227,
                down: false,
                modifiers: 0
            }
        ));
    }
    #[test]
    fn releasing_both_sides_keeps_modifier_until_last_up() {
        let mut k = Keyboard::default();
        k.key(162, 29, false, true, HostOs::Windows, KeyMode::Exact);
        k.key(163, 29, true, true, HostOs::Windows, KeyMode::Exact);
        let ups = k.release();
        assert!(matches!(
            ups[0],
            InputEvent::Key {
                modifiers: keymap::CONTROL,
                ..
            }
        ));
        assert!(matches!(ups[1], InputEvent::Key { modifiers: 0, .. }));
    }
    #[test]
    fn mapped_key_up_survives_policy_change_and_repeat() {
        let mut k = Keyboard::default();
        for _ in 0..3 {
            k.key(162, 29, false, true, HostOs::Mac, KeyMode::MacShortcuts);
        }
        let (v, _) = k.key(162, 29, false, false, HostOs::Windows, KeyMode::Exact);
        assert!(matches!(
            v[0],
            InputEvent::Key {
                hid_usage: 227,
                down: false,
                ..
            }
        ));
        assert!(k.release().is_empty());
    }
}
