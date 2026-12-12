//! Interactive-session evidence driver. Never called by the build/check scripts.
use crate::{
    input::{self, Button, Step},
    keymap::{HostOs, KeyMode},
};
use anyhow::{Context, Result, bail, ensure};
use sill_core::payloads::InputEvent;
use std::{collections::HashMap, time::Duration};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
struct Find {
    title: String,
    hwnd: Option<HWND>,
}
unsafe extern "system" fn enumerate(hwnd: HWND, l: LPARAM) -> windows::core::BOOL {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let find = unsafe { &mut *(l.0 as *mut Find) };
        let title = super::text(hwnd);
        let mut class = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut class) };
        let stream = String::from_utf16_lossy(&class[..n as usize]) == "SillViewer";
        if stream
            && unsafe { IsWindowVisible(hwnd) }.as_bool()
            && title.starts_with(&find.title)
            && find.hwnd.is_none()
        {
            find.hwnd = Some(hwnd);
            return true;
        }
        true
    }));
    result.unwrap_or(false).into()
}
fn send(events: &[INPUT]) -> Result<()> {
    let n = unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) };
    ensure!(
        n as usize == events.len(),
        "SendInput sent {n}/{} events (integrity/session mismatch?)",
        events.len()
    );
    Ok(())
}
fn keyboard(vk: u16, up: bool, extended: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                } | if extended {
                    KEYEVENTF_EXTENDEDKEY
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    }
}
fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
fn keys(chord: &str) -> Result<()> {
    let events = input::chord(chord, HostOs::Windows, KeyMode::Exact)?;
    for e in events {
        if let InputEvent::Key {
            hid_usage, down, ..
        } = e
        {
            let (vk, extended) = (1..=255u16)
                .filter(|vk| !matches!(vk, 16..=18))
                .flat_map(|vk| [false, true].map(move |e| (vk, e)))
                .find(|(vk, ext)| {
                    crate::keymap::usage(*vk, 0, *ext, HostOs::Windows, KeyMode::Exact)
                        == Some(hid_usage)
                })
                .context("no SendInput VK for chord")?;
            send(&[keyboard(vk, !down, extended)])?;
        }
    }
    Ok(())
}
fn move_screen(x: i32, y: i32) -> Result<()> {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ensure!(width > 1 && height > 1, "invalid virtual desktop");
    let ax = (((x - left) as i64 * 65535) / (width - 1) as i64).clamp(0, 65535) as i32;
    let ay = (((y - top) as i64 * 65535) / (height - 1) as i64).clamp(0, 65535) as i32;
    send(&[mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        ax,
        ay,
        0,
    )])
}
fn snapshot(hwnd: HWND, path: &str) -> Result<()> {
    unsafe {
        let mut r = RECT::default();
        let mut origin = POINT::default();
        GetClientRect(hwnd, &mut r)?;
        ensure!(
            ClientToScreen(hwnd, &mut origin).as_bool(),
            "snapshot coordinates"
        );
        ensure!(
            r.right > 0 && r.bottom > 0 && r.right <= 16384 && r.bottom <= 16384,
            "snapshot size"
        );
        let screen = GetDC(None);
        ensure!(!screen.is_invalid(), "screen DC");
        let dc = CreateCompatibleDC(Some(screen));
        if dc.is_invalid() {
            ReleaseDC(None, screen);
            bail!("snapshot DC");
        }
        let result = (|| -> Result<()> {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: r.right,
                    biHeight: -r.bottom,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let previous = SelectObject(dc, bitmap.into());
            let copied = BitBlt(
                dc,
                0,
                0,
                r.right,
                r.bottom,
                Some(screen),
                origin.x,
                origin.y,
                SRCCOPY | CAPTUREBLT,
            );
            let mut bytes = if copied.is_ok() && !bits.is_null() {
                std::slice::from_raw_parts(
                    bits.cast::<u8>(),
                    r.right as usize * r.bottom as usize * 4,
                )
                .to_vec()
            } else {
                vec![]
            };
            SelectObject(dc, previous);
            let _ = DeleteObject(bitmap.into());
            copied?;
            ensure!(!bytes.is_empty(), "snapshot bitmap");
            for pixel in bytes.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            image::save_buffer_with_format(
                path,
                &bytes,
                r.right as u32,
                r.bottom as u32,
                image::ColorType::Rgba8,
                image::ImageFormat::Png,
            )?;
            Ok(())
        })();
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result
    }
}
fn cad_menu(hwnd: HWND) -> Result<()> {
    // Windows reserves the physical chord; use the same command as Source > Ctrl+Alt+Del.
    unsafe {
        PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(super::CAD), LPARAM(0))?;
    }
    Ok(())
}
/// Use our own temporary local window for focus-loss evidence. No local keystrokes
/// are sent while it owns focus, and it is destroyed before restoring the viewer.
fn focus_cycle(hwnd: HWND, ms: u64) -> Result<()> {
    ensure!((25..=5000).contains(&ms), "focus_cycle_ms must be 25..5000");
    unsafe {
        let helper = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("STATIC"),
            windows::core::w!("Sill Viewer focus regression check"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            0,
            0,
            320,
            100,
            None,
            None,
            None,
            None,
        )?;
        let _ = SetForegroundWindow(helper);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while SendMessageW(hwnd, super::INPUT_STATE_MESSAGE, None, None).0 & 2 != 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        let released = SendMessageW(hwnd, super::INPUT_STATE_MESSAGE, None, None).0 & 2 == 0;
        std::thread::sleep(Duration::from_millis(ms));
        let _ = DestroyWindow(helper);
        let _ = SetForegroundWindow(hwnd);
        ensure!(released, "focus loss did not release captured input");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while SendMessageW(hwnd, super::INPUT_STATE_MESSAGE, None, None).0 & 2 == 0 {
            ensure!(
                std::time::Instant::now() < deadline,
                "focus return did not recapture viewer"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    Ok(())
}
#[derive(Default)]
struct NativeHeld(Vec<(u16, u16, bool)>);
impl Drop for NativeHeld {
    fn drop(&mut self) {
        for (vk, scan, ext) in self.0.drain(..).rev() {
            let mut event = keyboard(vk, true, ext);
            if scan != 0 {
                unsafe {
                    event.Anonymous.ki.wScan = scan;
                    event.Anonymous.ki.dwFlags |= KEYEVENTF_SCANCODE;
                }
            }
            let _ = send(&[event]);
        }
    }
}
pub fn run(mut flags: HashMap<String, String>) -> Result<()> {
    // sill-windows.exe's manifest already declares PerMonitorV2, and setting it again
    // fails with E_ACCESSDENIED. Only the awareness itself matters to script coordinates.
    unsafe {
        use windows::Win32::UI::HiDpi::*;
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            ensure!(
                AreDpiAwarenessContextsEqual(
                    GetThreadDpiAwarenessContext(),
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
                )
                .as_bool(),
                "drive needs per-monitor v2 DPI awareness"
            );
        }
    }
    let path = flags
        .remove("--script")
        .context("drive --script <JSON file> required")?;
    let title = flags.remove("--title").unwrap_or_default();
    ensure!(
        flags.is_empty(),
        "unknown drive options {:?}",
        flags.keys().collect::<Vec<_>>()
    );
    let steps: Vec<Step> = serde_json::from_slice(&std::fs::read(&path)?)?;
    let mut find = Find { title, hwnd: None };
    unsafe {
        EnumWindows(Some(enumerate), LPARAM((&mut find as *mut Find) as isize))?;
    }
    let hwnd = find.hwnd.context("viewer window title not found")?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    println!(
        "Requested foreground {} ({hwnd:?}); actual {:?}",
        super::text(hwnd),
        unsafe { GetForegroundWindow() }
    );
    let state = || unsafe { SendMessageW(hwnd, super::INPUT_STATE_MESSAGE, None, None).0 };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while state() & 1 == 0 {
        ensure!(
            std::time::Instant::now() < deadline,
            "viewer frame not ready"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(250));
    // Script coordinates are fractions of the DPI-aware client area.
    let move_to = |xy: [f64; 2]| -> Result<()> {
        let mut r = RECT::default();
        let mut p = POINT::default();
        unsafe {
            GetClientRect(hwnd, &mut r)?;
            ensure!(ClientToScreen(hwnd, &mut p).as_bool(), "ClientToScreen");
        }
        let x = p.x + (xy[0].clamp(0., 1.) * r.right as f64).round() as i32;
        let y = p.y + (xy[1].clamp(0., 1.) * r.bottom as f64).round() as i32;
        // Logical keyboard capture does not override WindowFromPoint. A system
        // overlay can cover a foreground viewer; never click through to it.
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        ensure!(
            unsafe { GetAncestor(hit, GA_ROOT) } == hwnd,
            "viewer is obscured at scripted pointer target; remove the covering window before retrying"
        );
        move_screen(x, y)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while unsafe { GetForegroundWindow() } != hwnd {
        ensure!(
            std::time::Instant::now() < deadline,
            "viewer never became foreground (actual {:?})",
            unsafe { GetForegroundWindow() }
        );
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Focus normally captures a ready stream. Keep the real click path for an
    // already-focused viewer whose capture was explicitly released.
    if state() & 2 == 0 {
        move_to([0.5, 0.5])?;
        std::thread::sleep(Duration::from_millis(100));
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point)?;
        }
        let hit = unsafe { WindowFromPoint(point) };
        ensure!(
            unsafe { GetAncestor(hit, GA_ROOT) } == hwnd,
            "viewer is obscured at capture click by {hit:?} ({})",
            super::text(hit)
        );
        send(&[
            mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0),
            mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0),
        ])?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while state() & 2 == 0 {
        ensure!(
            std::time::Instant::now() < deadline,
            "capture did not start; refusing to drop scripted keys"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("Confirmed input capture");
    let mut held = NativeHeld::default();
    for step in steps {
        ensure!(
            unsafe { GetForegroundWindow() } == hwnd && state() & 2 != 0,
            "viewer lost foreground/capture before {}; stopping input",
            step.label()
        );
        println!("SendInput {}", step.label());
        match step {
            Step::Wait { wait_ms } => std::thread::sleep(Duration::from_millis(wait_ms)),
            Step::Move { xy } => move_to(xy)?,
            Step::Click { click, button } => {
                move_to(click)?;
                let (a, b) = match button {
                    Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                    Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                };
                send(&[mouse(a, 0, 0, 0), mouse(b, 0, 0, 0)])?;
            }
            Step::Scroll { scroll } => {
                if scroll.dy != 0. {
                    send(&[mouse(
                        MOUSEEVENTF_WHEEL,
                        0,
                        0,
                        (scroll.dy * 20. * 120.).round() as i32 as u32,
                    )])?;
                }
                if scroll.dx != 0. {
                    send(&[mouse(
                        MOUSEEVENTF_HWHEEL,
                        0,
                        0,
                        (-scroll.dx * 20. * 120.).round() as i32 as u32,
                    )])?;
                }
            }
            Step::Keys { keys: s } => keys(&s)?,
            Step::Text { text: s } => {
                // Physical US keys where possible, Unicode packets for the remainder.
                let mut chars = s.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    // Control characters need physical keys too. Unicode LF packets
                    // are not equivalent to Return in the normal Win32 key path.
                    let control = match c {
                        '\n' | '\r' => Some(13),
                        '\t' => Some(9),
                        '\u{8}' => Some(8),
                        _ => None,
                    };
                    if let Some(vk) = control {
                        send(&[keyboard(vk, false, false), keyboard(vk, true, false)])?;
                        continue;
                    }
                    let mapping = unsafe { VkKeyScanW(c as u16) };
                    if c.len_utf16() == 1 && mapping != -1 && ((mapping as u16 >> 8) & !1) == 0 {
                        let shift = (mapping as u16 >> 8) & 1 != 0;
                        let vk = mapping as u16 & 255;
                        if shift {
                            send(&[keyboard(0xa0, false, false)])?;
                        }
                        send(&[keyboard(vk, false, false), keyboard(vk, true, false)])?;
                        if shift {
                            send(&[keyboard(0xa0, true, false)])?;
                        }
                    } else {
                        let mut units = [0; 2];
                        for &u in c.encode_utf16(&mut units).iter() {
                            let make = |up| INPUT {
                                r#type: INPUT_KEYBOARD,
                                Anonymous: INPUT_0 {
                                    ki: KEYBDINPUT {
                                        wScan: u,
                                        dwFlags: KEYEVENTF_UNICODE
                                            | if up {
                                                KEYEVENTF_KEYUP
                                            } else {
                                                KEYBD_EVENT_FLAGS(0)
                                            },
                                        ..Default::default()
                                    },
                                },
                            };
                            send(&[make(false), make(true)])?;
                        }
                    }
                }
            }
            Step::Png { png } => snapshot(hwnd, &png)?,
            Step::ExactKeys { exact_keys } => {
                // Invoke the same command as the Keys menu; all remote keys still
                // travel through SendInput and the viewer's live keyboard hook.
                let id = if exact_keys { super::EXACT } else { super::MAC };
                unsafe {
                    SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(id)), None);
                }
                ensure!(
                    (state() & 4 != 0) == exact_keys,
                    "key mode menu command failed"
                );
                println!(
                    "Keys menu: {}",
                    if exact_keys {
                        "Exact keys"
                    } else {
                        "Mac shortcuts"
                    }
                );
            }
            Step::Cad { cad: true } => {
                cad_menu(hwnd)?;
                std::thread::sleep(Duration::from_millis(100));
                move_to([0.5, 0.5])?;
                send(&[
                    mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0),
                    mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0),
                ])?;
            }
            Step::NativeKey { native_key: k } => {
                ensure!(
                    k.vk <= 255 && k.scan <= 255,
                    "native key outside Win32 range"
                );
                let mut event = keyboard(k.vk, !k.down, k.extended);
                if k.scan != 0 {
                    unsafe {
                        event.Anonymous.ki.wScan = k.scan;
                        event.Anonymous.ki.dwFlags |= KEYEVENTF_SCANCODE;
                    }
                }
                send(&[event])?;
                let physical = (k.vk, k.scan, k.extended);
                if k.down {
                    if !held.0.contains(&physical) {
                        held.0.push(physical);
                    }
                } else {
                    held.0.retain(|p| *p != physical);
                }
            }
            Step::FocusCycle { focus_cycle_ms } => focus_cycle(hwnd, focus_cycle_ms)?,
            Step::ImeCancel { ime_cancel } => {
                ensure!(ime_cancel, "ime_cancel must be true");
                unsafe {
                    SendMessageW(hwnd, WM_IME_STARTCOMPOSITION, None, None);
                }
                // Deliberately omit WM_IME_ENDCOMPOSITION: focus loss must clear it.
                focus_cycle(hwnd, 100)?;
            }
            Step::RecreateDevice { recreate_device } => {
                ensure!(recreate_device, "recreate_device must be true");
                unsafe {
                    SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(super::RECREATE_DEVICE)), None);
                }
            }
            Step::Resize { resize } => {
                ensure!(
                    resize.iter().all(|n| (64..=8192).contains(n)),
                    "resize outside 64..8192"
                );
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        resize[0] as i32,
                        resize[1] as i32,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Step::Cad { cad: false } => bail!("cad must be true"),
        }
        std::thread::sleep(Duration::from_millis(20));
        ensure!(
            unsafe { GetForegroundWindow() } == hwnd && state() & 2 != 0,
            "viewer lost foreground/capture after input step; stopping input"
        );
    }
    println!("Completed input script {path}");
    Ok(())
}
