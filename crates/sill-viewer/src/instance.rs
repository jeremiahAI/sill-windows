//! Connect owns one per-session named mutex; streams have independent lifetimes.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Open,
    Focus,
    Retry,
}
pub fn decision(owns_mutex: bool, window_exists: bool) -> Decision {
    if owns_mutex {
        Decision::Open
    } else if window_exists {
        Decision::Focus
    } else {
        Decision::Retry
    }
}
pub fn viewer_privilege(elevated: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !elevated,
        "Connect cannot run as administrator. Launch Sill normally, without Run as administrator, then choose Connect to a Device…"
    );
    Ok(())
}
#[cfg(windows)]
mod platform {
    use anyhow::Result;
    use windows::{
        Win32::{Foundation::*, System::Threading::*, UI::WindowsAndMessaging::*},
        core::w,
    };
    pub struct Instance(HANDLE);
    pub struct MigrationMutex(HANDLE);
    impl Drop for MigrationMutex {
        fn drop(&mut self) {
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }
    pub fn migration_mutex() -> Result<MigrationMutex> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Local\\SillWindows.ViewerMigration.v1"))?;
            let wait = WaitForSingleObject(h, 30_000);
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                let _ = CloseHandle(h);
                anyhow::bail!("Viewer data migration is busy; try again.");
            }
            Ok(MigrationMutex(h))
        }
    }
    pub fn require_unelevated() -> Result<()> {
        use windows::Win32::Security::*;
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
            let mut elevation = TOKEN_ELEVATION::default();
            let mut size = 0;
            let result = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of_val(&elevation) as u32,
                &mut size,
            );
            let _ = CloseHandle(token);
            result?;
            super::viewer_privilege(elevation.TokenIsElevated != 0)
        }
    }
    /// Null standard handles and bInheritHandles=FALSE, including redirected host logs.
    pub fn launch_viewer() -> Result<()> {
        require_unelevated()?;
        let exe = std::env::current_exe()?;
        use std::os::windows::ffi::OsStrExt;
        let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let cwd: Vec<u16> = exe
            .parent()
            .unwrap()
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut command: Vec<u16> = format!("\"{}\" view", exe.display())
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                windows::core::PCWSTR(app.as_ptr()),
                Some(windows::core::PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                windows::core::PCWSTR(cwd.as_ptr()),
                &startup,
                &mut info,
            )?;
            let _ = CloseHandle(info.hThread);
            let _ = CloseHandle(info.hProcess);
        }
        Ok(())
    }
    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    pub fn focus_window(hwnd: HWND) {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let popup = GetLastActivePopup(hwnd);
            let _ = SetForegroundWindow(if popup.is_invalid() { hwnd } else { popup });
        }
    }
    pub fn focus() -> bool {
        unsafe {
            if let Ok(hwnd) = FindWindowW(w!("SillConnect"), None) {
                focus_window(hwnd);
                true
            } else {
                false
            }
        }
    }
    pub enum Acquisition {
        Open(Instance),
        Existing(HWND),
    }
    pub fn acquire() -> Result<Acquisition> {
        // Creation and window publication can race. Retry only while the owner
        // is starting/exiting; never open a duplicate window after a timeout.
        for _ in 0..100 {
            unsafe {
                let handle = CreateMutexW(None, false, w!("Local\\SillWindows.Connect.v1"))?;
                let owned = GetLastError() != ERROR_ALREADY_EXISTS;
                let hwnd = if owned {
                    None
                } else {
                    FindWindowW(w!("SillConnect"), None).ok()
                };
                match super::decision(owned, hwnd.is_some()) {
                    super::Decision::Open => return Ok(Acquisition::Open(Instance(handle))),
                    super::Decision::Focus => {
                        let _ = CloseHandle(handle);
                        return Ok(Acquisition::Existing(hwnd.unwrap()));
                    }
                    super::Decision::Retry => {
                        let _ = CloseHandle(handle);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        anyhow::bail!("Connect is still starting. Try again in a moment.")
    }
}
#[cfg(windows)]
pub use platform::*;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_launch_focus_and_publication_race() {
        assert_eq!(decision(true, false), Decision::Open);
        assert_eq!(decision(false, true), Decision::Focus);
        assert_eq!(decision(false, false), Decision::Retry);
        assert_eq!(decision(true, true), Decision::Open);
    }
}

/// Reentrant window messages use this independently of the borrowed UI state.
pub struct Inbox<T> {
    queue: std::sync::Mutex<std::collections::VecDeque<T>>,
    closing: std::sync::atomic::AtomicBool,
}
impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            queue: Default::default(),
            closing: false.into(),
        }
    }
}
impl<T> Inbox<T> {
    pub fn accept(&self, item: T) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if self.closing.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        queue.push_back(item);
        true
    }
    pub fn pop(&self) -> Option<T> {
        self.queue.lock().unwrap().pop_front()
    }
    pub fn close(&self) {
        let _queue = self.queue.lock().unwrap();
        self.closing
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
#[cfg(test)]
mod inbox_tests {
    #[test]
    fn accepts_during_ui_borrow_and_rejects_shutdown() {
        let ui = std::cell::RefCell::new(());
        let inbox = super::Inbox::default();
        let _borrow = ui.borrow_mut();
        assert!(inbox.accept(42));
        assert_eq!(inbox.pop(), Some(42));
        inbox.close();
        assert!(!inbox.accept(43));
        assert_eq!(inbox.pop(), None);
    }
}

#[cfg(test)]
mod privilege_tests {
    #[test]
    fn elevated_viewer_is_refused_with_actionable_message() {
        assert!(super::viewer_privilege(false).is_ok());
        let error = super::viewer_privilege(true).unwrap_err().to_string();
        assert!(
            error.contains("cannot run as administrator") && error.contains("Launch Sill normally")
        );
    }
}
