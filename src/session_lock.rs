//! Console witnesses on a dedicated native message thread. The callback narrows
//! the send gate before any catalog/capture/placement work runs.
use crate::{
    lock_policy::{Desktop, Note, Reader, Reading, Witness},
    session::Host,
};
use anyhow::{Result, ensure};
use std::{
    cell::RefCell,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{RemoteDesktop::*, StationsAndDesktops::*, Threading::GetCurrentProcessId},
        UI::WindowsAndMessaging::*,
    },
    core::PWSTR,
};
pub fn own_session() -> Result<u32> {
    let mut id = 0;
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut id)?;
    }
    Ok(id)
}
pub fn console_session() -> u32 {
    unsafe { WTSGetActiveConsoleSessionId() }
}
pub fn session_reading(id: u32) -> Result<Reading> {
    unsafe {
        let mut b = PWSTR::null();
        let mut n = 0;
        WTSQuerySessionInformationW(None, id, WTSSessionInfoEx, &mut b, &mut n)?;
        let result = (|| {
            ensure!(n as usize >= size_of::<WTSINFOEXW>(), "short WTSINFOEX");
            let info = std::ptr::read_unaligned(b.0.cast::<WTSINFOEXW>());
            ensure!(info.Level == 1, "WTSINFOEX level");
            let v = info.Data.WTSInfoExLevel1;
            if v.SessionState != WTSActive {
                return Ok(Reading::OffConsole);
            }
            match v.SessionFlags as u32 {
                WTS_SESSIONSTATE_UNLOCK => Ok(Reading::Unlocked),
                WTS_SESSIONSTATE_LOCK => Ok(Reading::ScreenLocked),
                _ => anyhow::bail!("unknown WTS lock flags"),
            }
        })();
        WTSFreeMemory(b.0.cast());
        result
    }
}
fn local_console(id: u32) -> Result<Reading> {
    if console_session() != id {
        return Ok(Reading::OffConsole);
    }
    unsafe {
        let mut b = PWSTR::null();
        let mut n = 0;
        WTSQuerySessionInformationW(None, id, WTSClientProtocolType, &mut b, &mut n)?;
        let result = if n >= 2 {
            let protocol = std::ptr::read_unaligned(b.0.cast::<u16>());
            Ok(if protocol == 0 {
                Reading::Unlocked
            } else {
                Reading::OffConsole
            })
        } else {
            Err(anyhow::anyhow!("short WTS protocol"))
        };
        WTSFreeMemory(b.0.cast());
        result
    }
}
pub fn desktop_name(h: HDESK) -> Result<String> {
    let mut name = [0u16; 256];
    let mut bytes = 0;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(h.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            Some(&mut bytes),
        )?;
    }
    let n = name.iter().position(|v| *v == 0).unwrap_or(name.len());
    Ok(String::from_utf16(&name[..n])?)
}
fn input_desktop() -> Desktop {
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(h) => {
                let name = desktop_name(h);
                let _ = CloseDesktop(h);
                match name {
                    Ok(n) if n.eq_ignore_ascii_case("Default") => Desktop::Default,
                    Ok(n) if n.eq_ignore_ascii_case("Winlogon") => Desktop::Secure,
                    Ok(_) => Desktop::Unknown,
                    Err(_) => Desktop::Unknown,
                }
            }
            Err(e) if e.code() == E_ACCESSDENIED => Desktop::Secure,
            Err(_) => Desktop::Unknown,
        }
    }
}
struct Watch {
    host: Arc<Host>,
    reader: Reader,
    started: Instant,
    own: u32,
}
impl Watch {
    fn publish(&mut self) {
        if let Some(reading) = self
            .reader
            .look(self.reader.witnesses, self.started.elapsed())
        {
            self.host.set_lock_reading(reading);
        }
    }
    fn note(&mut self, event: u32) {
        let note = match event {
            WTS_SESSION_LOCK => Note::ScreenLocked,
            WTS_SESSION_UNLOCK => Note::ScreenUnlocked,
            WTS_CONSOLE_CONNECT => Note::OnConsole,
            WTS_CONSOLE_DISCONNECT
            | WTS_REMOTE_CONNECT
            | WTS_REMOTE_DISCONNECT
            | WTS_SESSION_LOGOFF => Note::OffConsole,
            _ => return,
        };
        self.reader.note(note);
        // Publish restrictive notes through Reader before making system calls.
        self.publish();
        self.look();
    }
    fn look(&mut self) {
        self.reader.observe(
            Witness::read(local_console(self.own).ok()),
            Witness::read(session_reading(self.own).ok()),
            input_desktop(),
        );
        self.publish();
    }
}
thread_local! {static WATCH:RefCell<Option<Watch>>=const {RefCell::new(None)};}
unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_WTSSESSION_CHANGE {
        WATCH.with(|slot| {
            if let Some(watch) = slot.borrow_mut().as_mut()
                && l.0 as u32 == watch.own
            {
                watch.note(w.0 as u32);
            }
        });
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let own = own_session()?;
            let hwnd = crate::platform_window::message_window("SillSessionLock", Some(wndproc))?;
            let mut delay = Duration::from_millis(100);
            loop {
                match unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } {
                    Ok(()) => break,
                    Err(e) => tracing::warn!("lock notification registration will retry: {e}"),
                }
                let until = Instant::now() + delay;
                while Instant::now() < until {
                    if host.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            WATCH.with(|slot| {
                *slot.borrow_mut() = Some(Watch {
                    host: host.clone(),
                    reader: Reader::default(),
                    started: Instant::now(),
                    own,
                })
            });
            let mut next = Instant::now();
            let mut devices = false;
            while !host.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                let connected = host.has_sessions();
                if connected != devices {
                    devices = connected;
                    next = Instant::now();
                }
                let mut msg = MSG::default();
                unsafe {
                    while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                if Instant::now() >= next {
                    WATCH.with(|s| {
                        if let Some(w) = s.borrow_mut().as_mut() {
                            w.look();
                        }
                    });
                    next = Instant::now()
                        + if host.has_sessions() {
                            Duration::from_millis(250)
                        } else {
                            Duration::from_secs(1)
                        };
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            unsafe {
                let _ = WTSUnRegisterSessionNotification(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            WATCH.with(|slot| *slot.borrow_mut() = None);
            Ok(())
        })();
        if let Err(e) = result {
            tracing::error!("lock witnesses unavailable; gate stays closed: {e:#}");
        }
    })
}
