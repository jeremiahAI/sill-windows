use crate::{
    payloads::StreamSource,
    session::Host,
    wire::{Message, kind},
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows::Win32::{
    System::Com::*,
    UI::{Accessibility::*, WindowsAndMessaging::*},
};

fn focused(source: StreamSource, uia: Option<&IUIAutomation>) -> (bool, bool) {
    unsafe {
        let foreground = GetForegroundWindow();
        match source {
            StreamSource::None {} => return (false, false),
            StreamSource::Window { id }
                if GetAncestor(foreground, GA_ROOT) != crate::sizer::hwnd(id) =>
            {
                return (false, false);
            }
            _ => {}
        }
        let thread = GetWindowThreadProcessId(foreground, None);
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let caret = GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndCaret.0.is_null();
        // Query password status before the caret fallback: never label a known password edit unsecure.
        if let Some(uia) = uia
            && let Ok(element) = uia.GetFocusedElement()
        {
            let belongs = (|| {
                let walker = uia.ControlViewWalker().ok()?;
                let mut ancestor = element.clone();
                for _ in 0..64 {
                    if let Ok(handle) = ancestor.CurrentNativeWindowHandle()
                        && !handle.0.is_null()
                        && GetAncestor(handle, GA_ROOT) == foreground
                    {
                        return Some(true);
                    }
                    ancestor = walker.GetParentElement(&ancestor).ok()?;
                }
                None
            })()
            .unwrap_or(false);
            if belongs {
                let password = element.CurrentIsPassword().is_ok_and(|v| v.as_bool());
                let control = element.CurrentControlType().ok();
                let value = element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok();
                let read_only = value
                    .as_ref()
                    .and_then(|v| v.CurrentIsReadOnly().ok())
                    .map(|v| v.as_bool());
                let text_edit = element
                    .GetCurrentPropertyValue(UIA_IsTextEditPatternAvailablePropertyId)
                    .ok()
                    .and_then(|v| bool::try_from(&v).ok())
                    .unwrap_or(false);
                return crate::stage2::uia_text_focus(
                    control == Some(UIA_EditControlTypeId),
                    control == Some(UIA_DocumentControlTypeId),
                    read_only,
                    text_edit,
                    password,
                );
            }
        }
        let mut class = [0u16; 128];
        let n = GetClassNameW(info.hwndFocus, &mut class).max(0) as usize;
        let edit = String::from_utf16_lossy(&class[..n])
            .to_lowercase()
            .contains("edit");
        let style = GetWindowLongW(info.hwndFocus, GWL_STYLE) as u32;
        if edit && style & ES_READONLY as u32 != 0 {
            return (false, false);
        }
        let secure = edit && style & ES_PASSWORD as u32 != 0;
        (caret || edit, secure)
    }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        let uia = crate::uia::automation();
        let mut previous = (false, false);
        let mut candidate = previous;
        let mut since = Instant::now();
        while !host.shutdown.load(Ordering::Acquire) {
            if host.has_sessions() && !host.lock_snapshot().reading.protected() {
                let source = host.desired.lock().unwrap().source;
                let next = focused(source, uia.as_ref());
                if next != candidate {
                    candidate = next;
                    since = Instant::now();
                }
                if candidate != previous && since.elapsed() >= Duration::from_millis(120) {
                    previous = candidate;
                    tracing::info!(
                        editable = previous.0,
                        secure = previous.1,
                        "text focus changed"
                    );
                    if let Ok(m) = Message::json(
                        kind::TEXT_FOCUS,
                        &serde_json::json!({"editable":previous.0,"secure":previous.1}),
                    ) {
                        host.publish("focus", m);
                    }
                }
            } else {
                if previous != (false, false) {
                    tracing::info!(editable = false, secure = false, "text focus changed");
                }
                previous = (false, false);
                candidate = previous;
                since = Instant::now();
                host.state.lock().unwrap().remove("focus");
            }
            std::thread::sleep(Duration::from_millis(75));
        }
        drop(uia);
        CoUninitialize();
    })
}
