//! Physical Windows keyboard positions -> USB keyboard page 0x07, with host policy.
use serde::{Deserialize, Serialize};
use sill_core::payloads::InputEvent;
pub const SHIFT: u64 = 1 << 17;
pub const CONTROL: u64 = 1 << 18;
pub const OPTION: u64 = 1 << 19;
pub const COMMAND: u64 = 1 << 20;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostOs {
    #[default]
    Mac,
    Windows,
}
impl HostOs {
    pub fn from_wire(os: Option<&str>) -> Self {
        if os == Some("windows") {
            Self::Windows
        } else {
            Self::Mac
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyMode {
    #[default]
    MacShortcuts,
    Exact,
}
/// Modifier bits describing the physical keyboard before host policy is applied.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct Modifiers {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub win: bool,
}
fn swap(os: HostOs, mode: KeyMode) -> bool {
    os == HostOs::Mac && mode == KeyMode::MacShortcuts
}
pub fn modifiers(m: Modifiers, os: HostOs, mode: KeyMode) -> u64 {
    let (ctrl, win) = if swap(os, mode) {
        (COMMAND, CONTROL)
    } else {
        (CONTROL, COMMAND)
    };
    (if m.ctrl { ctrl } else { 0 })
        | (if m.win { win } else { 0 })
        | (if m.alt { OPTION } else { 0 })
        | (if m.shift { SHIFT } else { 0 })
}
pub fn modifier_bit(usage: u16) -> u64 {
    match usage {
        0xe0 | 0xe4 => CONTROL,
        0xe1 | 0xe5 => SHIFT,
        0xe2 | 0xe6 => OPTION,
        0xe3 | 0xe7 => COMMAND,
        _ => 0,
    }
}
fn scan_usage(scan: u16) -> Option<u16> {
    let row = |start: u16, usages: &[u16]| usages.get(scan.wrapping_sub(start) as usize).copied();
    match scan {
        2..=10 => Some(0x1e + scan - 2),
        11 => Some(0x27),
        12 => Some(0x2d),
        13 => Some(0x2e),
        16..=25 => row(
            16,
            &[0x14, 0x1a, 8, 0x15, 0x17, 0x1c, 0x18, 0xc, 0x12, 0x13],
        ),
        26 => Some(0x2f),
        27 => Some(0x30),
        30..=38 => row(30, &[4, 0x16, 7, 9, 0xa, 0xb, 0xd, 0xe, 0xf]),
        39 => Some(0x33),
        40 => Some(0x34),
        41 => Some(0x35),
        43 => Some(0x31),
        44..=50 => row(44, &[0x1d, 0x1b, 6, 0x19, 5, 0x11, 0x10]),
        51 => Some(0x36),
        52 => Some(0x37),
        53 => Some(0x38),
        86 => Some(0x64),
        _ => None,
    }
}
pub fn usage(vk: u16, scan: u16, extended: bool, os: HostOs, mode: KeyMode) -> Option<u16> {
    if crate::interaction::altgr_control(vk, scan) {
        return None;
    }
    let placed = matches!(vk,0x30..=0x5a|0xba..=0xc0|0xdb..=0xdf|0xe2);
    let u = if placed
        && !extended
        && let Some(u) = scan_usage(scan)
    {
        u
    } else {
        match vk {
            0x41..=0x5a => 4 + vk - 0x41,
            0x31..=0x39 => 0x1e + vk - 0x31,
            0x30 => 0x27,
            0x70..=0x7b => 0x3a + vk - 0x70,
            0x7c..=0x87 => 0x68 + vk - 0x7c,
            0x08 => 0x2a,
            0x09 => 0x2b,
            0x0d => {
                if extended {
                    0x58
                } else {
                    0x28
                }
            }
            0x1b => 0x29,
            0x20 => 0x2c,
            0xbd => 0x2d,
            0xbb => 0x2e,
            0xdb => 0x2f,
            0xdd => 0x30,
            0xdc => 0x31,
            0xba => 0x33,
            0xde => 0x34,
            0xc0 | 0xdf => 0x35,
            0xbc => 0x36,
            0xbe => 0x37,
            0xbf => 0x38,
            0xe2 => 0x64,
            0x14 => 0x39,
            0x2c => 0x46,
            0x91 => 0x47,
            0x13 | 0x03 => 0x48,
            0x2d => {
                if extended {
                    0x49
                } else {
                    0x62
                }
            }
            0x24 => {
                if extended {
                    0x4a
                } else {
                    0x5f
                }
            }
            0x21 => {
                if extended {
                    0x4b
                } else {
                    0x61
                }
            }
            0x2e => {
                if extended {
                    0x4c
                } else {
                    0x63
                }
            }
            0x23 => {
                if extended {
                    0x4d
                } else {
                    0x59
                }
            }
            0x22 => {
                if extended {
                    0x4e
                } else {
                    0x5b
                }
            }
            0x27 => {
                if extended {
                    0x4f
                } else {
                    0x5e
                }
            }
            0x25 => {
                if extended {
                    0x50
                } else {
                    0x5c
                }
            }
            0x28 => {
                if extended {
                    0x51
                } else {
                    0x5a
                }
            }
            0x26 => {
                if extended {
                    0x52
                } else {
                    0x60
                }
            }
            0x0c => 0x5d,
            0x90 => 0x53,
            0x6f => 0x54,
            0x6a => 0x55,
            0x6d => 0x56,
            0x6b => 0x57,
            0x6c => 0x85,
            0x6e => 0x63,
            0x60 => 0x62,
            0x61..=0x69 => 0x59 + vk - 0x61,
            0x10 => {
                if scan == 0x36 {
                    0xe5
                } else {
                    0xe1
                }
            }
            0xa0 => 0xe1,
            0xa1 => 0xe5,
            0x11 => {
                if extended {
                    0xe4
                } else {
                    0xe0
                }
            }
            0xa2 => 0xe0,
            0xa3 => 0xe4,
            0x12 => {
                if extended {
                    0xe6
                } else {
                    0xe2
                }
            }
            0xa4 => 0xe2,
            0xa5 => 0xe6,
            0x5b => 0xe3,
            0x5c => 0xe7,
            0x5d => 0x65,
            _ => return None,
        }
    };
    Some(if swap(os, mode) {
        match u {
            0xe0 => 0xe3,
            0xe4 => 0xe7,
            0xe3 => 0xe0,
            0xe7 => 0xe4,
            _ => u,
        }
    } else {
        u
    })
}
pub fn event(
    vk: u16,
    scan: u16,
    extended: bool,
    down: bool,
    held: Modifiers,
    os: HostOs,
    mode: KeyMode,
) -> Option<InputEvent> {
    usage(vk, scan, extended, os, mode).map(|hid_usage| InputEvent::Key {
        hid_usage,
        down,
        modifiers: modifiers(held, os, mode),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Deserialize)]
    struct Case {
        name: String,
        vk: u16,
        scan: u16,
        extended: bool,
        down: bool,
        held: Modifiers,
        host_os: HostOs,
        mode: KeyMode,
        expected: serde_json::Value,
    }
    #[test]
    fn shared_fixture() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../../fixtures/keymap/windows-viewer.json"))
                .unwrap();
        assert!(cases.len() > 200);
        for c in cases {
            let got = event(c.vk, c.scan, c.extended, c.down, c.held, c.host_os, c.mode).unwrap();
            assert_eq!(serde_json::to_value(got).unwrap(), c.expected, "{}", c.name);
        }
    }
    #[test]
    fn unsupported_key_and_os_defaults() {
        assert!(usage(0xffff, 0, false, HostOs::Mac, KeyMode::Exact).is_none());
        assert_eq!(HostOs::from_wire(None), HostOs::Mac);
        assert_eq!(HostOs::from_wire(Some("macos")), HostOs::Mac);
    }
    #[test]
    fn oem8_and_altgr() {
        for (scan, hid) in [(0x29, 0x35), (0x35, 0x38), (0, 0x35)] {
            assert_eq!(
                usage(0xdf, scan, false, HostOs::Mac, KeyMode::Exact),
                Some(hid)
            );
        }
        assert_eq!(
            usage(0xa2, 0x21d, false, HostOs::Mac, KeyMode::MacShortcuts),
            None
        );
    }
    #[test]
    fn physical_position_wins_over_layout_vk() {
        assert_eq!(
            usage(0x5a, 0x15, false, HostOs::Windows, KeyMode::Exact),
            Some(0x1c)
        );
    }
}
