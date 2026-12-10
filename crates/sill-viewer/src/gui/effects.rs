//! Win32 effects that can synchronously reenter our procedures run without state borrows.
use super::*;
use std::{cell::Cell, collections::VecDeque};
thread_local! {
    static QUEUE: RefCell<VecDeque<Box<dyn FnOnce()>>> = RefCell::new(VecDeque::new());
    static FLUSHING: Cell<bool> = const { Cell::new(false) };
}
pub fn defer(effect: impl FnOnce() + 'static) {
    QUEUE.with(|q| q.borrow_mut().push_back(Box::new(effect)));
}
pub fn flush() {
    if FLUSHING.with(|f| f.replace(true)) {
        return;
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FLUSHING.with(|f| f.set(false));
        }
    }
    let _reset = Reset;
    loop {
        let effect = QUEUE.with(|q| q.borrow_mut().pop_front());
        let Some(effect) = effect else {
            break;
        };
        effect();
    }
}
fn report(result: windows::core::Result<()>) {
    if let Err(e) = result {
        tracing::error!("deferred window effect: {e}");
    }
}
#[allow(clippy::too_many_arguments)]
pub unsafe fn position(
    hwnd: HWND,
    after: Option<HWND>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> windows::core::Result<()> {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            report(SetWindowPos(hwnd, after, x, y, w, h, flags));
        }
    });
    Ok(())
}
pub unsafe fn move_window(
    hwnd: HWND,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    repaint: bool,
) -> windows::core::Result<()> {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            report(MoveWindow(hwnd, x, y, w, h, repaint));
        }
    });
    Ok(())
}
pub unsafe fn destroy(hwnd: HWND) -> windows::core::Result<()> {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            report(DestroyWindow(hwnd));
        }
    });
    Ok(())
}
pub unsafe fn focus(hwnd: Option<HWND>) -> windows::core::Result<HWND> {
    defer(move || unsafe {
        if hwnd.is_none_or(|h| IsWindow(Some(h)).as_bool()) {
            let _ = SetFocus(hwnd);
        }
    });
    Ok(HWND::default())
}
pub unsafe fn show(hwnd: HWND, command: SHOW_WINDOW_CMD) -> windows::core::BOOL {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindow(hwnd, command);
        }
    });
    false.into()
}
pub unsafe fn enable(hwnd: HWND, enabled: bool) -> windows::core::Result<()> {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = EnableWindow(hwnd, enabled);
        }
    });
    Ok(())
}
pub unsafe fn foreground(hwnd: HWND) -> windows::core::BOOL {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = SetForegroundWindow(hwnd);
        }
    });
    false.into()
}
pub unsafe fn release_capture(owner: HWND) -> windows::core::Result<()> {
    defer(move || unsafe {
        // Focus notifications can run inside a native BUTTON's mouse-down.
        // Never cancel that button's press, including after a deferred handoff.
        if GetCapture() == owner {
            let _ = ReleaseCapture();
        }
    });
    Ok(())
}
pub unsafe fn capture(hwnd: HWND) -> HWND {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            SetCapture(hwnd);
        }
    });
    HWND::default()
}
pub unsafe fn set_menu(hwnd: HWND, menu: Option<HMENU>) -> windows::core::Result<()> {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            report(SetMenu(hwnd, menu));
        }
    });
    Ok(())
}
pub unsafe fn style(hwnd: HWND, style: isize) {
    defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! { static SIZES: Cell<i32> = const { Cell::new(0) }; }
    #[test]
    fn deferred_stream_release_preserves_native_button_capture() {
        unsafe {
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("ended"),
                WS_OVERLAPPED,
                0,
                0,
                200,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let button = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Reconnect"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                100,
                32,
                Some(parent),
                Some(HMENU(RECONNECT as *mut _)),
                None,
                None,
            )
            .unwrap();
            // A release queued by the stream can execute after a native control
            // acquired capture during its mouse-down/focus notifications.
            SetCapture(parent);
            release_capture(parent).unwrap();
            SetCapture(button);
            flush();
            assert_eq!(GetCapture(), button);
            ReleaseCapture().unwrap();
            SetCapture(parent);
            release_capture(parent).unwrap();
            flush();
            assert_ne!(GetCapture(), parent);
            DestroyWindow(parent).unwrap();
        }
    }
    unsafe extern "system" fn sized(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<()>;
        if msg == WM_SIZE && !ptr.is_null() {
            let available = unsafe { &*ptr }.try_borrow_mut().is_ok();
            SIZES.with(|n| n.set(if available { n.get() + 1 } else { -100 }));
        }
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }
    #[test]
    fn deferred_geometry_delivers_size_after_state_borrow_ends() {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(sized),
                    hInstance: instance.into(),
                    lpszClassName: w!("SillDeferredSizeTest"),
                    ..Default::default()
                }),
                0
            );
            let state = Box::new(RefCell::new(()));
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("SillDeferredSizeTest"),
                w!("test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                200,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&*state as *const RefCell<()>) as isize,
            );
            let borrow = state.borrow_mut();
            position(hwnd, None, 0, 0, 640, 460, SWP_NOZORDER | SWP_NOACTIVATE).unwrap();
            assert_eq!(SIZES.with(|n| n.get()), 0);
            drop(borrow);
            flush();
            assert!(SIZES.with(|n| n.get()) > 0);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd).unwrap();
        }
    }
}
