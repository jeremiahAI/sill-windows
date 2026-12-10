use crate::{payloads::StreamSource, session::Host};
use anyhow::{Result, ensure};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};
// Console close callbacks run on a Windows control thread. Keep only a Weak
// host and wait a bounded interval for native placement cleanup before returning.
static CONSOLE_HOST: std::sync::Mutex<Option<std::sync::Weak<Host>>> = std::sync::Mutex::new(None);
fn end_session(host: &Host) {
    host.request_shutdown();
    if let Some(input) = host.input.get() {
        input.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !input.stopped() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
unsafe extern "system" fn console_control(code: u32) -> windows::core::BOOL {
    use windows::Win32::System::Console::*;
    if !matches!(
        code,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        return windows::core::BOOL(0);
    }
    let host = CONSOLE_HOST
        .lock()
        .ok()
        .and_then(|h| h.as_ref().and_then(std::sync::Weak::upgrade));
    if let Some(host) = host {
        end_session(&host);
        return windows::core::BOOL(1);
    }
    windows::core::BOOL(0)
}
pub struct ConsoleHandler;
impl ConsoleHandler {
    pub fn register(host: &Arc<Host>) -> Result<Self> {
        *CONSOLE_HOST.lock().unwrap() = Some(Arc::downgrade(host));
        unsafe {
            windows::Win32::System::Console::SetConsoleCtrlHandler(Some(console_control), true)?;
        }
        Ok(Self)
    }
}
impl Drop for ConsoleHandler {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(
                Some(console_control),
                false,
            );
        }
        if let Ok(mut host) = CONSOLE_HOST.lock() {
            *host = None;
        }
    }
}
const CALLBACK: u32 = WM_APP + 1;
struct TrayContext {
    host: Arc<Host>,
    icon: NOTIFYICONDATAW,
    restart: u32,
    show_icon: bool,
}
thread_local! { static CONTEXT: std::cell::RefCell<Option<TrayContext>> = const {std::cell::RefCell::new(None)}; }
unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_QUERYENDSESSION {
        return LRESULT(1);
    }
    let handled = CONTEXT.with(|context| {
        let context = context.borrow();
        let Some(context) = context.as_ref() else {
            return false;
        };
        if m == WM_ENDSESSION && w.0 != 0 {
            end_session(&context.host);
            return true;
        }
        if m == context.restart && context.show_icon {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_ADD, &context.icon);
            }
            return true;
        }
        if m == CALLBACK && [WM_RBUTTONUP, WM_LBUTTONUP, WM_CONTEXTMENU].contains(&(l.0 as u32)) {
            if let Err(e) = menu(h, &context.host) {
                tracing::warn!("tray menu: {e:#}");
            }
            return true;
        }
        false
    });
    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(h, m, w, l) }
    }
}
unsafe fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) -> Result<()> {
    let text = crate::apps::wide(text);
    unsafe {
        AppendMenuW(menu, flags, id, PCWSTR(text.as_ptr()))?;
    }
    Ok(())
}
fn status(host: &Host) -> String {
    let connected = host
        .connected
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if connected.is_empty() {
        return "Sill — waiting for a device".into();
    }
    let source = host.desired.lock().unwrap().source;
    let title = match source {
        StreamSource::Window { id } => host
            .catalog
            .borrow()
            .iter()
            .find(|w| w.id == id)
            .map_or_else(|| "Window".into(), |w| w.title.clone()),
        StreamSource::Desktop {} => "Desktop".into(),
        StreamSource::None {} => "No stream".into(),
    };
    format!("{connected} — {title}")
}
fn menu(hwnd: HWND, host: &Arc<Host>) -> Result<()> {
    unsafe {
        let menu = CreatePopupMenu()?;
        let result = (|| -> Result<()> {
            append(menu, MF_STRING | MF_DISABLED, 0, &status(host))?;
            append(menu, MF_SEPARATOR, 0, "")?;
            append(menu, MF_STRING, 4, "Connect to a Device…")?;
            append(menu, MF_STRING, 1, "Pair new device…")?;
            let devices = host.identity.lock().unwrap().devices.clone();
            for (i, device) in devices.iter().take(512).enumerate() {
                let child = CreatePopupMenu()?;
                let attach = (|| -> Result<()> {
                    append(child, MF_STRING, 100 + i, "Remove")?;
                    append(
                        menu,
                        MF_POPUP,
                        child.0 as usize,
                        &device.name.replace('&', "&&"),
                    )?;
                    Ok(())
                })();
                if let Err(e) = attach {
                    let _ = DestroyMenu(child);
                    return Err(e);
                }
            }
            append(menu, MF_SEPARATOR, 0, "")?;
            append(menu, MF_STRING, 2, "Open log folder")?;
            append(menu, MF_STRING, 3, "Quit")?;
            let mut point = POINT::default();
            GetCursorPos(&mut point)?;
            let _ = SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                Some(0),
                hwnd,
                None,
            )
            .0 as usize;
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            match selected {
                4 => launch_viewer()?,
                1 => {
                    // Show codes off the icon's event thread, keeping Quit/Remove responsive.
                    let host = host.clone();
                    std::thread::spawn(move || match host.open_pairing(&crate::host_addresses()) {
                        Ok(text) => {
                            let text = crate::apps::wide(&text);
                            MessageBoxW(
                                None,
                                PCWSTR(text.as_ptr()),
                                w!("Pair Sill device"),
                                MB_OK | MB_SETFOREGROUND,
                            );
                        }
                        Err(e) => tracing::error!("pairing window: {e:#}"),
                    });
                }
                2 => {
                    let path = host.identity.lock().unwrap().directory.clone();
                    let path = crate::apps::wide(&path.to_string_lossy());
                    ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(path.as_ptr()),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    );
                }
                3 => {
                    host.request_shutdown();
                }
                n if n >= 100 && n - 100 < devices.len() => {
                    host.remove_device(&devices[n - 100].fingerprint)?;
                }
                _ => {}
            }
            Ok(())
        })();
        let _ = DestroyMenu(menu);
        result
    }
}
pub fn start(host: Arc<Host>, show_icon: bool) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        unsafe {
            if windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            )
            .is_err()
            {
                return;
            }
        }
        let result = (|| -> Result<()> {
            let hwnd = crate::platform_window::hidden_window("SillTray", Some(wndproc))?;
            let mut icon = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: CALLBACK,
                ..Default::default()
            };
            unsafe {
                icon.hIcon = LoadIconW(None, IDI_APPLICATION)?;
            }
            let tip: Vec<u16> = "Sill for Windows".encode_utf16().collect();
            icon.szTip[..tip.len()].copy_from_slice(&tip);
            if show_icon {
                unsafe {
                    ensure!(
                        Shell_NotifyIconW(NIM_ADD, &icon).as_bool(),
                        "Shell_NotifyIconW"
                    );
                }
            }
            let restart = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
            unsafe {
                ChangeWindowMessageFilterEx(hwnd, restart, MSGFLT_ALLOW, None)?;
            }
            CONTEXT.with(|c| {
                *c.borrow_mut() = Some(TrayContext {
                    host: host.clone(),
                    icon,
                    restart,
                    show_icon,
                })
            });
            tracing::info!("tray started");
            while !host.shutdown.load(Ordering::Acquire) {
                let mut message = MSG::default();
                unsafe {
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe {
                CONTEXT.with(|c| {
                    c.borrow_mut().take();
                });
                let _ = Shell_NotifyIconW(NIM_DELETE, &icon);
                let _ = DestroyWindow(hwnd);
            }
            Ok(())
        })();
        if let Err(e) = result {
            tracing::error!("tray: {e:#}");
        }
        unsafe {
            windows::Win32::System::Com::CoUninitialize();
        }
    })
}

/// Run the same executable in an isolated viewer process. Normal hosts inherit
/// their current user's token; an elevated host refuses to launch a viewer.
fn launch_viewer() -> Result<()> {
    if sill_viewer::instance::focus() {
        return Ok(());
    }
    sill_viewer::instance::launch_viewer()
}
