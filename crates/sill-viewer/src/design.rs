//! Platform-independent viewer presentation policy. Coordinates are DIPs until rasterization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
pub fn px(dips: f64, dpi: u32) -> i32 {
    (dips * dpi as f64 / 96.).round() as i32
}
pub fn grid_columns(width: f64) -> usize {
    (((width - 56. + 12.) / 192.).floor() as usize).max(1)
}
pub fn tile_rect(index: usize, width: i32, dpi: u32, scroll: i32) -> Rect {
    let dips = width as f64 * 96. / dpi.max(1) as f64;
    let columns = grid_columns(dips);
    let tile = ((dips - 56. - (columns - 1) as f64 * 12.) / columns as f64).min(240.);
    Rect {
        x: px(28. + (index % columns) as f64 * (tile + 12.), dpi),
        y: px(100. + (index / columns) as f64 * 168., dpi) - scroll,
        width: px(tile, dpi),
        height: px(156., dpi),
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RttColor {
    Unknown,
    Green,
    Amber,
    Red,
}
pub fn rtt_color(ms: Option<f64>) -> RttColor {
    match ms.filter(|ms| ms.is_finite() && *ms >= 0.) {
        None => RttColor::Unknown,
        Some(ms) if ms < 40. => RttColor::Green,
        Some(ms) if ms < 120. => RttColor::Amber,
        _ => RttColor::Red,
    }
}
pub fn state_line(nearby: bool, last_connected: Option<f64>, now: f64) -> String {
    if nearby {
        return "● Nearby".into();
    }
    let Some(when) = last_connected else {
        return "Saved".into();
    };
    let days = ((now - when).max(0.) / 86400.) as u64;
    match days {
        0 => "Remote · last connected today".into(),
        1 => "Remote · last connected 1 day ago".into(),
        n => format!("Remote · last connected {n} days ago"),
    }
}
pub fn toolbar_visible(
    connected: bool,
    animations: bool,
    near_top: bool,
    menu_open: bool,
    since_seen_ms: u128,
) -> bool {
    connected && (!animations || near_top || menu_open || since_seen_ms < 2000)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Desktop,
    Pc,
    Laptop,
    Phone,
    Tablet,
}
pub fn platform(os: Option<&str>, name: &str) -> Platform {
    let os = os.unwrap_or_default().to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    if os.contains("ipad") || os.contains("tablet") {
        Platform::Tablet
    } else if os.contains("iphone") || os.contains("ios") || os.contains("android") {
        Platform::Phone
    } else if os.contains("windows") {
        Platform::Pc
    } else if os.contains("laptop")
        || (os.contains("mac") && (name.contains("macbook") || name.contains("laptop")))
    {
        Platform::Laptop
    } else {
        Platform::Desktop
    }
}
/// Clamp saved DIP dimensions using the destination monitor, never the creation monitor.
pub fn restored_size(saved: [i32; 2], work: [i32; 2], dpi: u32, stream: bool) -> (i32, i32) {
    let minimum = if stream { [700., 420.] } else { [520., 380.] };
    let size = std::array::from_fn::<_, 2, _>(|i| {
        let min = px(minimum[i], dpi);
        px(saved[i] as f64, dpi).clamp(min, work[i].max(min))
    });
    (size[0], size[1])
}
#[derive(Debug, PartialEq, Eq)]
pub struct DialogRows {
    pub code_label: i32,
    pub code_field: i32,
    pub code_error: i32,
    pub footnote: i32,
    pub buttons: i32,
    pub client_height: i32,
}
pub fn dialog_rows(address_error: bool, code_error: bool) -> DialogRows {
    let address = if address_error { 30 } else { 0 };
    let code = if code_error { 36 } else { 0 };
    DialogRows {
        code_label: 140 + address,
        code_field: 172 + address,
        code_error: 202 + address,
        footnote: 206 + address + code,
        buttons: 260 + address + code,
        client_height: 336.max(300 + address + code),
    }
}
pub fn keyboard_context(x: i32, y: i32) -> bool {
    x == -1 && y == -1
}
pub fn release_inside(pressed: bool, x: i32, y: i32, width: i32, height: i32) -> bool {
    pressed && x >= 0 && y >= 0 && x < width && y < height
}
#[derive(Debug, PartialEq, Eq)]
pub enum LocalShortcut {
    Connect,
    Add,
    Close,
}
pub fn local_shortcut(
    captured: bool,
    stream: bool,
    vk: u16,
    ctrl: bool,
    alt: bool,
) -> Option<LocalShortcut> {
    if captured {
        return None;
    }
    match (vk, ctrl, alt) {
        (0x4b, true, false) => Some(LocalShortcut::Connect),
        (0x4e, true, false) if !stream => Some(LocalShortcut::Add),
        (0x57, true, false) | (0x73, false, true) => Some(LocalShortcut::Close),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_columns_and_maximum_width() {
        for (width, columns) in [(520., 2), (640., 3), (700., 3), (820., 4), (1100., 5)] {
            assert_eq!(grid_columns(width), columns);
        }
        assert_eq!(grid_columns(180.), 1);
        assert!(tile_rect(0, 520, 96, 0).width <= 240);
    }
    #[test]
    fn tile_rects_scale_and_scroll_at_96_144_192() {
        for dpi in [96, 144, 192] {
            let width = px(640., dpi);
            let a = tile_rect(0, width, dpi, 0);
            let b = tile_rect(1, width, dpi, 0);
            let c = tile_rect(3, width, dpi, px(20., dpi));
            assert_eq!(
                a,
                Rect {
                    x: px(28., dpi),
                    y: px(100., dpi),
                    width: px(560. / 3., dpi),
                    height: px(156., dpi)
                }
            );
            assert!(b.x >= a.x + a.width + px(11., dpi));
            assert_eq!(c.x, a.x);
            assert_eq!(c.y, px(248., dpi));
            assert!(tile_rect(2, width, dpi, 0).x + a.width <= width - px(28., dpi) + 1);
        }
    }
    #[test]
    fn latency_boundaries_and_invalid_samples() {
        for value in [None, Some(-1.), Some(f64::NAN)] {
            assert_eq!(rtt_color(value), RttColor::Unknown);
        }
        for (ms, color) in [
            (0., RttColor::Green),
            (39.9, RttColor::Green),
            (40., RttColor::Amber),
            (119.9, RttColor::Amber),
            (120., RttColor::Red),
        ] {
            assert_eq!(rtt_color(Some(ms)), color);
        }
    }
    #[test]
    fn host_state_copy() {
        assert_eq!(state_line(true, None, 0.), "● Nearby");
        assert_eq!(state_line(false, None, 0.), "Saved");
        assert_eq!(
            state_line(false, Some(100.), 0.),
            "Remote · last connected today"
        );
        assert_eq!(
            state_line(false, Some(0.), 86400.),
            "Remote · last connected 1 day ago"
        );
        assert_eq!(
            state_line(false, Some(0.), 172800.),
            "Remote · last connected 2 days ago"
        );
    }
    #[test]
    fn toolbar_reveal_timeout_and_reduced_motion() {
        assert!(!toolbar_visible(false, false, true, true, 0));
        assert!(toolbar_visible(true, false, false, false, 99999));
        assert!(toolbar_visible(true, true, true, false, 99999));
        assert!(toolbar_visible(true, true, false, true, 99999));
        assert!(toolbar_visible(true, true, false, false, 1999));
        assert!(!toolbar_visible(true, true, false, false, 2000));
    }
    #[test]
    fn tolerant_platform_symbols() {
        assert_eq!(platform(Some("Windows 11"), "my-pc"), Platform::Pc);
        assert_eq!(platform(Some("macOS 15"), "MacBook Pro"), Platform::Laptop);
        assert_eq!(platform(Some("iPhone"), "phone"), Platform::Phone);
        assert_eq!(platform(Some("iPadOS"), "tablet"), Platform::Tablet);
        assert_eq!(platform(None, "my-pc"), Platform::Desktop);
    }
    #[test]
    fn restore_uses_destination_monitor_dpi_and_clamps() {
        for dpi in [96, 144, 192] {
            assert_eq!(
                restored_size([640, 460], [4000, 3000], dpi, false),
                (px(640., dpi), px(460., dpi))
            );
            assert_eq!(
                restored_size([1100, 720], [4000, 3000], dpi, true),
                (px(1100., dpi), px(720., dpi))
            );
            assert_eq!(
                restored_size([1, -1], [4000, 3000], dpi, true),
                (px(700., dpi), px(420., dpi))
            );
        }
        assert_eq!(
            restored_size([9999, 9999], [1920, 1080], 192, false),
            (1920, 1080)
        );
    }
    #[test]
    fn dialog_error_rows_never_overlap() {
        for address in [false, true] {
            for code in [false, true] {
                let r = dialog_rows(address, code);
                assert!(r.code_label >= if address { 166 } else { 140 });
                assert!(r.code_field >= r.code_label + 20);
                assert!(r.code_error >= r.code_field + 20);
                if code {
                    assert!(r.footnote >= r.code_error + 32);
                }
                assert!(r.buttons >= r.footnote + 38);
                assert!(r.buttons + 32 <= r.client_height - 8);
            }
        }
    }
    #[test]
    fn context_menu_keyboard_sentinel_requires_both_coordinates() {
        assert!(keyboard_context(-1, -1));
        assert!(!keyboard_context(-1, 200));
        assert!(!keyboard_context(200, -1));
    }
    #[test]
    fn toolbar_requires_same_button_press_and_inside_release() {
        assert!(!release_inside(false, 10, 10, 28, 28));
        assert!(release_inside(true, 0, 0, 28, 28));
        for (x, y) in [(-1, 10), (10, -1), (28, 10), (10, 28)] {
            assert!(!release_inside(true, x, y, 28, 28));
        }
    }
    #[test]
    fn viewer_shortcuts_require_released_capture() {
        for stream in [false, true] {
            for (vk, ctrl, alt, expected) in [
                (0x4b, true, false, Some(LocalShortcut::Connect)),
                (0x57, true, false, Some(LocalShortcut::Close)),
                (0x73, false, true, Some(LocalShortcut::Close)),
                (
                    0x4e,
                    true,
                    false,
                    if stream {
                        None
                    } else {
                        Some(LocalShortcut::Add)
                    },
                ),
            ] {
                assert_eq!(local_shortcut(false, stream, vk, ctrl, alt), expected);
                assert_eq!(local_shortcut(true, stream, vk, ctrl, alt), None);
            }
        }
        assert_eq!(local_shortcut(false, false, 0x4b, true, true), None);
    }
}
