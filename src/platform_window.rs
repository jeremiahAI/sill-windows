use anyhow::Result;
use windows::{
    Win32::{Foundation::*, System::LibraryLoader::*, UI::WindowsAndMessaging::*},
    core::PCWSTR,
};
pub fn message_window(name: &str, proc: WNDPROC) -> Result<HWND> {
    create_window(name, proc, true)
}
pub fn hidden_window(name: &str, proc: WNDPROC) -> Result<HWND> {
    create_window(name, proc, false)
}
fn create_window(name: &str, proc: WNDPROC, message_only: bool) -> Result<HWND> {
    let class: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: instance.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        Ok(CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(class.as_ptr()),
            if message_only {
                WINDOW_STYLE(0)
            } else {
                WS_POPUP
            },
            0,
            0,
            0,
            0,
            if message_only {
                Some(HWND_MESSAGE)
            } else {
                None
            },
            None,
            Some(instance.into()),
            None,
        )?)
    }
}
