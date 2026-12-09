//! Physical mouse reports. Injected SendInput moves never reseed Android's touch pointer.
use crate::{
    payloads::StreamSource,
    session::Host,
    wire::{Message, kind},
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};
use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
pub static REMOTE_INPUT_SERIAL: AtomicU64 = AtomicU64::new(0);
static X: AtomicI32 = AtomicI32::new(0);
static Y: AtomicI32 = AtomicI32::new(0);
static SERIAL: AtomicU64 = AtomicU64::new(0);
static MOVE: AtomicU64 = AtomicU64::new(0);
unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && w.0 as u32 == WM_MOUSEMOVE {
            let event = &*(l.0 as *const MSLLHOOKSTRUCT);
            if event.flags & LLMHF_INJECTED == 0 {
                // Single hook writer, sequence lock; no allocation, mutex or desktop query here.
                MOVE.fetch_add(1, Ordering::SeqCst);
                X.store(event.pt.x, Ordering::SeqCst);
                Y.store(event.pt.y, Ordering::SeqCst);
                SERIAL.store(
                    REMOTE_INPUT_SERIAL.load(Ordering::Acquire),
                    Ordering::SeqCst,
                );
                MOVE.fetch_add(1, Ordering::SeqCst);
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || unsafe {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let hook_worker = std::thread::spawn(move || {
            let mut msg = MSG::default();
            // Force creation of the queue before publishing its thread ID.
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let thread_id = windows::Win32::System::Threading::GetCurrentThreadId();
            let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .ok()
                .map(Into::into);
            let installed = SetWindowsHookExW(WH_MOUSE_LL, Some(hook), module, 0);
            let _ = ready_tx.send(thread_id);
            let installed = match installed {
                Ok(hook) => hook,
                Err(e) => {
                    tracing::warn!("physical mouse hook: {e}");
                    return;
                }
            };
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(installed);
        });
        let Ok(thread_id) = ready_rx.recv() else {
            return;
        };
        let mut previous = HashMap::new();
        let mut last_move = 0;
        while !host.shutdown.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(16));
            if host.lock_snapshot().reading.protected() {
                previous.clear();
                continue;
            }
            let generation = MOVE.load(Ordering::SeqCst);
            let candidate = (
                X.load(Ordering::SeqCst),
                Y.load(Ordering::SeqCst),
                SERIAL.load(Ordering::SeqCst),
            );
            let latest = if generation != last_move
                && generation % 2 == 0
                && generation == MOVE.load(Ordering::SeqCst)
            {
                last_move = generation;
                Some(candidate)
            } else {
                None
            };
            let active = host.input_counts.lock().unwrap().clone();
            previous.retain(|id, _| active.contains_key(id));
            if let Some((x, y, serial)) = latest
                && host.has_sessions()
                && serial == REMOTE_INPUT_SERIAL.load(Ordering::Acquire)
            {
                let source = host.desired.lock().unwrap().source;
                if let Ok(rect) = crate::sizer::source_rect(source) {
                    let p = POINT { x, y };
                    let visible = match source {
                        StreamSource::Window { id } => {
                            let hit = WindowFromPoint(p);
                            let target = crate::sizer::hwnd(id);
                            GetAncestor(hit, GA_ROOT) == target
                                || GetAncestor(hit, GA_ROOTOWNER) == target
                        }
                        StreamSource::Desktop {} => true,
                        _ => false,
                    };
                    let inside = visible
                        && x >= rect.left
                        && x < rect.right
                        && y >= rect.top
                        && y < rect.bottom;
                    let counts = host.input_counts.lock().unwrap().clone();
                    // Recheck after taking counts; any subsequent input makes this report stale on Android.
                    if serial == REMOTE_INPUT_SERIAL.load(Ordering::Acquire) {
                        for (id, seen) in counts {
                            let report = crate::stage2::pointer_report(
                                seen,
                                inside,
                                (x - rect.left) as f64 / (rect.right - rect.left).max(1) as f64,
                                (y - rect.top) as f64 / (rect.bottom - rect.top).max(1) as f64,
                            );
                            if previous.get(&id) == Some(&report) {
                                continue;
                            }
                            previous.insert(id, report.clone());
                            if let Ok(message) = Message::json(kind::MAC_POINTER, &report) {
                                host.send_to(id, message);
                            }
                        }
                    }
                }
            }
        }
        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        let _ = hook_worker.join();
    })
}
