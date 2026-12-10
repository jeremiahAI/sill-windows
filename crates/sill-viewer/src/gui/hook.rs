//! One long-lived hook pump; capture changes never spawn or join a UI thread.
use super::KEY_MESSAGE;
use crate::interaction::{HookKeys, altgr_control};
use anyhow::{Context, Result};
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};
use windows::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY},
        WindowsAndMessaging::*,
    },
};
struct State {
    target: usize,
    capture: Arc<AtomicBool>,
    epoch: Arc<AtomicU32>,
    keys: HookKeys,
    active: Arc<AtomicBool>,
}
thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }
unsafe extern "system" fn callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let swallow = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let Some(s) = s.as_mut() else {
                return false;
            };
            let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
            if altgr_control(k.vkCode as u16, k.scanCode as u16) {
                return false;
            }
            let hwnd = HWND(s.target as *mut _);
            let captured =
                s.capture.load(Ordering::Acquire) && unsafe { GetForegroundWindow() } == hwnd;
            let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let swallow = s.keys.event(k.vkCode as u16, down, captured);
            if captured {
                let packed = (k.scanCode as usize & 0xffff)
                    | ((k.flags.contains(LLKHF_EXTENDED) as usize) << 16)
                    | ((down as usize) << 17)
                    | ((s.epoch.load(Ordering::Acquire) as usize) << 32);
                // Injected events intentionally follow the same policy as physical keys.
                if unsafe {
                    PostMessageW(
                        Some(hwnd),
                        KEY_MESSAGE,
                        WPARAM(k.vkCode as usize),
                        LPARAM(packed as isize),
                    )
                }
                .is_err()
                {
                    // The UI timer must release already-sent keys. Keep capture
                    // true until it observes the failure and performs that release.
                    s.active.store(false, Ordering::Release);
                }
            }
            swallow
        });
        if swallow {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}
pub struct Hook {
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}
impl Hook {
    pub fn install(hwnd: HWND, capture: Arc<AtomicBool>, epoch: Arc<AtomicU32>) -> Result<Self> {
        let target = hwnd.0 as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let (quit, alive) = (stop.clone(), active.clone());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        thread::spawn(move || unsafe {
            let mut keys = HookKeys::default();
            for vk in 0..256 {
                // Generic modifier state aliases the side keys; only seed sides,
                // otherwise a generic seed could outlive every side's key-up.
                if !matches!(vk, 0x10..=0x12) {
                    keys.seed(vk, GetAsyncKeyState(VIRTUAL_KEY(vk).0 as i32) < 0);
                }
            }
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    target,
                    capture,
                    epoch,
                    keys,
                    active: alive.clone(),
                })
            });
            let result = (|| -> Result<_> {
                Ok(SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(callback),
                    Some(GetModuleHandleW(None)?.into()),
                    0,
                )?)
            })();
            match result {
                Ok(hook) => {
                    alive.store(true, Ordering::Release);
                    let _ = tx.send(Ok(()));
                    // A short pump timeout makes shutdown independent of PostThreadMessage.
                    let mut msg = MSG::default();
                    while !quit.load(Ordering::Acquire) {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let _ =
                            MsgWaitForMultipleObjectsEx(None, 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                    alive.store(false, Ordering::Release);
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("{e:#}")));
                }
            }
            STATE.with(|s| *s.borrow_mut() = None);
        });
        let started = rx
            .recv_timeout(Duration::from_secs(2))
            .context("hook startup timeout")
            .and_then(|r| r.map_err(anyhow::Error::msg));
        if let Err(e) = started {
            stop.store(true, Ordering::Release);
            return Err(e);
        }
        Ok(Self { stop, active })
    }
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}
impl Drop for Hook {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
