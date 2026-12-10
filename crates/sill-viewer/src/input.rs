use crate::keymap::{self, HostOs, KeyMode, Modifiers};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sill_core::{
    payloads::{InputEvent, PointerAction},
    wire::{Message, kind},
};

pub fn message(event: &InputEvent) -> Result<Message> {
    Message::json(kind::INPUT, event)
}
fn fraction(v: f64) -> f64 {
    if v.is_finite() { v.clamp(0., 1.) } else { 0. }
}
pub fn pointer(action: PointerAction, xy: [f64; 2]) -> InputEvent {
    InputEvent::Pointer {
        action,
        x: fraction(xy[0]),
        y: fraction(xy[1]),
    }
}
pub fn scroll(xy: [f64; 2], dx: f64, dy: f64) -> Result<InputEvent> {
    ensure!(dx.is_finite() && dy.is_finite(), "non-finite scroll");
    Ok(InputEvent::Scroll {
        x: fraction(xy[0]),
        y: fraction(xy[1]),
        dx,
        dy,
    })
}
fn named(s: &str) -> Option<(u16, bool)> {
    if s.len() == 1 {
        let c = s.as_bytes()[0];
        return Some((
            match c {
                b'a'..=b'z' => u16::from(c.to_ascii_uppercase()),
                b'0'..=b'9' => u16::from(c),
                b' ' => 32,
                _ => return None,
            },
            false,
        ));
    }
    Some(match s {
        "ctrl" | "control" => (162, false),
        "shift" => (160, false),
        "alt" | "option" => (164, false),
        "win" | "meta" | "cmd" | "command" => (91, true),
        "enter" | "return" => (13, false),
        "tab" => (9, false),
        "esc" | "escape" => (27, false),
        "space" => (32, false),
        "backspace" => (8, false),
        "delete" | "del" => (46, true),
        "home" => (36, true),
        "end" => (35, true),
        "pageup" | "pgup" => (33, true),
        "pagedown" | "pgdn" => (34, true),
        "left" => (37, true),
        "up" => (38, true),
        "right" => (39, true),
        "down" => (40, true),
        _ => {
            let n: u16 = s.strip_prefix('f')?.parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            (111 + n, false)
        }
    })
}
fn held(usages: &[u16]) -> Modifiers {
    Modifiers {
        ctrl: usages.iter().any(|v| matches!(v, 162 | 163)),
        shift: usages.iter().any(|v| matches!(v, 160 | 161)),
        alt: usages.iter().any(|v| matches!(v, 164 | 165)),
        win: usages.iter().any(|v| matches!(v, 91 | 92)),
    }
}
pub fn chord(s: &str, os: HostOs, mode: KeyMode) -> Result<Vec<InputEvent>> {
    let parts: Vec<_> = s.split('+').map(|p| p.trim().to_lowercase()).collect();
    ensure!(!parts.is_empty(), "empty chord");
    let mut keys = Vec::new();
    for p in parts {
        keys.push(named(&p).with_context(|| format!("unknown chord key {p}"))?);
    }
    ensure!(
        keys[..keys.len() - 1]
            .iter()
            .all(|(vk, _)| matches!(vk, 162 | 160 | 164 | 91)),
        "only modifiers may precede a chord key"
    );
    let mut out = vec![];
    let mut pressed = vec![];
    for &(vk, ext) in &keys {
        pressed.push(vk);
        out.push(
            keymap::event(vk, 0, ext, true, held(&pressed), os, mode).context("unmapped key")?,
        );
    }
    for &(vk, ext) in keys.iter().rev() {
        pressed.pop();
        out.push(keymap::event(vk, 0, ext, false, held(&pressed), os, mode).unwrap());
    }
    Ok(out)
}
/// US-layout representable characters use the same physical keymap as chords.
/// Unicode has no universal physical key: preserve it as one kind-8 text event per scalar.
pub fn text(s: &str, os: HostOs, mode: KeyMode) -> Result<Vec<InputEvent>> {
    let mut out = vec![];
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
        }
        let (vk, shift) = match c {
            'a'..='z' => (c.to_ascii_uppercase() as u16, false),
            'A'..='Z' => (c as u16, true),
            '0'..='9' => (c as u16, false),
            '\n' | '\r' => (13, false),
            '\t' => (9, false),
            '\u{8}' => (8, false),
            ' ' => (32, false),
            _ => {
                let plain = "-=[]\\;'`,./";
                let shifted = "_+{}|:\"~<>?";
                if let Some(i) = plain.find(c) {
                    (
                        [189, 187, 219, 221, 220, 186, 222, 192, 188, 190, 191][i],
                        false,
                    )
                } else if let Some(i) = shifted.find(c) {
                    (
                        [189, 187, 219, 221, 220, 186, 222, 192, 188, 190, 191][i],
                        true,
                    )
                } else if let Some(i) = "!@#$%^&*()".find(c) {
                    ([49, 50, 51, 52, 53, 54, 55, 56, 57, 48][i], true)
                } else {
                    out.push(InputEvent::Text {
                        text: c.to_string(),
                    });
                    continue;
                }
            }
        };
        if shift {
            out.push(
                keymap::event(
                    160,
                    0,
                    false,
                    true,
                    Modifiers {
                        shift: true,
                        ..Default::default()
                    },
                    os,
                    mode,
                )
                .unwrap(),
            );
        }
        for down in [true, false] {
            out.push(
                keymap::event(
                    vk,
                    0,
                    false,
                    down,
                    Modifiers {
                        shift,
                        ..Default::default()
                    },
                    os,
                    mode,
                )
                .unwrap(),
            );
        }
        if shift {
            out.push(keymap::event(160, 0, false, false, Modifiers::default(), os, mode).unwrap());
        }
    }
    Ok(out)
}
/// Secure attention must be literal Control+Alt+Delete, bypassing Mac shortcut policy.
pub fn cad() -> Vec<InputEvent> {
    chord("ctrl+alt+delete", HostOs::Windows, KeyMode::Exact).unwrap()
}
#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scroll {
    #[serde(default)]
    pub dx: f64,
    #[serde(default)]
    pub dy: f64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeKey {
    pub vk: u16,
    #[serde(default)]
    pub scan: u16,
    #[serde(default)]
    pub extended: bool,
    pub down: bool,
}
#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Step {
    Wait {
        wait_ms: u64,
    },
    Move {
        #[serde(rename = "move")]
        xy: [f64; 2],
    },
    Click {
        click: [f64; 2],
        #[serde(default)]
        button: Button,
    },
    Scroll {
        scroll: Scroll,
    },
    Keys {
        keys: String,
    },
    Text {
        text: String,
    },
    Png {
        png: String,
    },
    Cad {
        cad: bool,
    },
    ExactKeys {
        exact_keys: bool,
    },
    NativeKey {
        native_key: NativeKey,
    },
    FocusCycle {
        focus_cycle_ms: u64,
    },
    ImeCancel {
        ime_cancel: bool,
    },
    Resize {
        resize: [u32; 2],
    },
    RecreateDevice {
        recreate_device: bool,
    },
}
impl Step {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Wait { .. } => "Wait",
            Self::Move { .. } => "Move",
            Self::Click { .. } => "Click",
            Self::Scroll { .. } => "Scroll",
            Self::Keys { .. } => "Keys",
            Self::Text { .. } => "Text (redacted)",
            Self::Png { .. } => "Png",
            Self::Cad { .. } => "Cad",
            Self::ExactKeys { .. } => "ExactKeys",
            Self::NativeKey { .. } => "NativeKey",
            Self::FocusCycle { .. } => "FocusCycle",
            Self::ImeCancel { .. } => "ImeCancel",
            Self::Resize { .. } => "Resize",
            Self::RecreateDevice { .. } => "RecreateDevice",
        }
    }

    pub fn events(&self, xy: &mut [f64; 2], os: HostOs, mode: KeyMode) -> Result<Vec<InputEvent>> {
        Ok(match self {
            Self::Move { xy: p } => {
                *xy = *p;
                vec![pointer(PointerAction::Move, *p)]
            }
            Self::Click { click, button } => {
                *xy = *click;
                let (a, b) = match button {
                    Button::Left => (PointerAction::LeftDown, PointerAction::LeftUp),
                    Button::Right => (PointerAction::RightDown, PointerAction::RightUp),
                };
                vec![pointer(a, *click), pointer(b, *click)]
            }
            Self::Scroll { scroll: s } => vec![scroll(*xy, s.dx, s.dy)?],
            Self::Keys { keys } => chord(keys, os, mode)?,
            Self::Text { text: s } => text(s, os, mode)?,
            Self::Cad { cad: true } => cad(),
            Self::Cad { cad: false } => bail!("cad must be true"),
            Self::ExactKeys { .. }
            | Self::NativeKey { .. }
            | Self::FocusCycle { .. }
            | Self::ImeCancel { .. }
            | Self::Resize { .. }
            | Self::RecreateDevice { .. } => bail!("step requires the GUI driver"),
            _ => vec![],
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn ctrl_c_to_mac_and_release() {
        let v = chord("ctrl+c", HostOs::Mac, KeyMode::MacShortcuts).unwrap();
        let j: Vec<_> = v.iter().map(|v| serde_json::to_value(v).unwrap()).collect();
        assert_eq!(
            j[0],
            json!({"key":{"hidUsage":227,"down":true,"modifiers":1048576}})
        );
        assert_eq!(j[1]["key"]["hidUsage"], 6);
        assert_eq!(j[1]["key"]["modifiers"], 1048576);
        assert_eq!(j[3]["key"]["modifiers"], 0);
    }
    #[test]
    fn literal_cad() {
        let v = cad();
        assert_eq!(v.len(), 6);
        let j: Vec<_> = v.iter().map(|v| serde_json::to_value(v).unwrap()).collect();
        assert_eq!(
            j[2],
            json!({"key":{"hidUsage":76,"down":true,"modifiers":786432}})
        );
        assert_eq!(j[5]["key"]["modifiers"], 0);
    }
    #[test]
    fn pointer_wheel_wire() {
        assert_eq!(
            serde_json::to_value(pointer(PointerAction::Move, [f64::NAN, 2.])).unwrap(),
            json!({"pointer":{"_0":"move","x":0.,"y":1.}})
        );
        let e = scroll([0.5, 0.5], 0.01, -0.02).unwrap();
        assert_eq!(message(&e).unwrap().kind, 8);
        assert!(scroll([0., 0.], f64::NAN, 0.).is_err());
    }
    #[test]
    fn scripts_strict_and_text() {
        assert!(serde_json::from_str::<Vec<Step>>(r#"[{"wait_ms":1,"keys":"a"}]"#).is_err());
        assert!(chord("a+b", HostOs::Mac, KeyMode::Exact).is_err());
        assert_eq!(
            text("aA\r\n中", HostOs::Windows, KeyMode::Exact)
                .unwrap()
                .len(),
            9
        );
    }
}
