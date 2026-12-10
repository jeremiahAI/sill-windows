//! Privileged console helper lifecycle and unprivileged host bridge.
use crate::{
    lock_policy::{Reading, Snapshot},
    secure_protocol::{self as protocol, NativeInput, Pixels, Request},
    service::Lease,
    session_lock,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    os::windows::io::AsRawHandle,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{JobObjects::*, Pipes::*, RemoteDesktop::*, Threading::*},
        UI::Input::KeyboardAndMouse::*,
    },
    core::{BOOL, PCWSTR, PWSTR},
};

pub struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
fn image(process: HANDLE) -> Result<Vec<u16>> {
    let mut path = vec![0u16; 32768];
    let mut n = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut n,
        )?;
    }
    path.truncate(n as usize);
    Ok(path)
}
/// Keep a process handle open while authenticating to avoid PID reuse within the check.
pub fn verify_client(pipe: HANDLE, session: u32) -> Result<(u32, u32)> {
    unsafe {
        let mut client_session = 0;
        let mut pid = 0;
        GetNamedPipeClientSessionId(pipe, &mut client_session)?;
        GetNamedPipeClientProcessId(pipe, &mut pid)?;
        ensure!(
            session != 0 && session != u32::MAX && client_session == session,
            "secure client is not on the console"
        );
        let process = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut actual = 0;
        ProcessIdToSessionId(pid, &mut actual)?;
        ensure!(actual == session, "secure process session mismatch");
        let own = image(GetCurrentProcess())?;
        let client = image(process.0)?;
        ensure!(
            windows::Win32::Globalization::CompareStringOrdinal(&own, &client, true)
                == windows::Win32::Globalization::CSTR_EQUAL,
            "secure client executable differs from service/helper"
        );
        let mut client_token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut client_token)?;
        let client_token = Handle(client_token);
        let mut own_token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
            &mut own_token,
        )?;
        let own_token = Handle(own_token);
        enable_privilege(own_token.0, SE_TCB_NAME)?;
        let mut console_token = HANDLE::default();
        WTSQueryUserToken(session, &mut console_token)?;
        let console_token = Handle(console_token);
        let client_user = token_user(client_token.0)?;
        let console_user = token_user(console_token.0)?;
        let client_user = &*(client_user.as_ptr().cast::<TOKEN_USER>());
        let console_user = &*(console_user.as_ptr().cast::<TOKEN_USER>());
        ensure!(
            EqualSid(client_user.User.Sid, console_user.User.Sid).is_ok(),
            "secure client user differs from console user"
        );
        Ok((pid, session))
    }
}
fn token_user(token: HANDLE) -> Result<Vec<usize>> {
    unsafe {
        let mut n = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut n);
        ensure!(n > 0 && n < 65536, "token user size");
        let mut b = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(token, TokenUser, Some(b.as_mut_ptr().cast()), n, &mut n)?;
        Ok(b)
    }
}
fn require_system() -> Result<()> {
    unsafe {
        let mut t = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t)?;
        let t = Handle(t);
        let user = token_user(t.0)?;
        let user = &*(user.as_ptr().cast::<TOKEN_USER>());
        ensure!(
            IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool(),
            "secure-helper is service-only (LocalSystem required)"
        );
    }
    Ok(())
}
fn enable_privilege(token: HANDLE, name: PCWSTR) -> Result<()> {
    unsafe {
        let mut luid = LUID::default();
        LookupPrivilegeValueW(None, name, &mut luid)?;
        let p = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        SetLastError(ERROR_SUCCESS);
        AdjustTokenPrivileges(token, false, Some(&p), 0, None, None)?;
        ensure!(
            GetLastError() != ERROR_NOT_ALL_ASSIGNED,
            "service token lacks required privilege"
        );
    }
    Ok(())
}
struct Child {
    process: Handle,
    _job: Handle,
    updates: NamedPipeServer,
    session: u32,
}
impl Drop for Child {
    fn drop(&mut self) {
        unsafe {
            let _ = TerminateProcess(self.process.0, 0);
            let _ = WaitForSingleObject(self.process.0, 2000);
        }
    }
}
async fn launch(session: u32, token: &[u8; 32]) -> Result<Child> {
    require_system()?;
    unsafe {
        let mut service = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
            &mut service,
        )?;
        let service = Handle(service);
        for privilege in [
            SE_TCB_NAME,
            SE_ASSIGNPRIMARYTOKEN_NAME,
            SE_INCREASE_QUOTA_NAME,
        ] {
            enable_privilege(service.0, privilege)?;
        }
        let mut primary = HANDLE::default();
        DuplicateTokenEx(
            service.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )?;
        let primary = Handle(primary);
        SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            4,
        )?;
        let control_name = format!(
            r"\\.\pipe\SillSecureControl-{:032x}",
            rand::random::<u128>()
        );
        let updates = control_pipe(&control_name)?;

        let exe = std::env::current_exe()?;
        let exe = crate::vdd::wide(exe.to_str().context("service exe path")?);
        let mut command = crate::vdd::wide(format!(
            "\"{}\" secure-helper",
            String::from_utf16_lossy(&exe[..exe.len() - 1])
        ));
        let mut desktop = crate::vdd::wide(r"winsta0\Winlogon");
        // Random SYSTEM-only duplex control pipe; no token in environment/argv.
        let mut environment = crate::vdd::wide(format!(
            "SILL_SECURE_CONTROL={}\0SystemRoot={}\0",
            control_name,
            std::env::var("SystemRoot")?
        ));
        environment.push(0);
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let job = Handle(CreateJobObjectW(None, None)?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )?;
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            Some(primary.0),
            PCWSTR(exe.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            Some(environment.as_ptr().cast()),
            None,
            &startup,
            &mut pi,
        )?;
        let process = Handle(pi.hProcess);
        let thread = Handle(pi.hThread);
        if let Err(e) = AssignProcessToJobObject(job.0, process.0) {
            let _ = TerminateProcess(process.0, 1);
            return Err(e.into());
        }
        let mut child = Child {
            process,
            _job: job,
            updates,
            session,
        };
        ensure!(ResumeThread(thread.0) != u32::MAX, "resume secure helper");
        tokio::time::timeout(Duration::from_secs(2), child.updates.connect()).await??;
        let mut pid = 0;
        GetNamedPipeClientProcessId(HANDLE(child.updates.as_raw_handle()), &mut pid)?;
        ensure!(
            pid == GetProcessId(child.process.0),
            "control pipe client mismatch"
        );
        child.update(token).await?;
        Ok(child)
    }
}
impl Child {
    async fn update(&mut self, token: &[u8; 32]) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::time::timeout(Duration::from_secs(2), async {
            self.updates.write_all(token).await?;
            ensure!(
                self.updates.read_u8().await? == protocol::ACK,
                "token acknowledgement"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
    fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }
}
#[derive(Default)]
pub struct Keeper {
    lease: Lease,
    child: Option<Child>,
}
impl Keeper {
    pub fn sas(&mut self, pid: u32, limiter: &mut crate::service::SasLimiter) -> Result<()> {
        self.tick();
        ensure!(
            self.child.as_ref().is_some_and(Child::alive),
            "SAS secure helper lease is unavailable"
        );
        limiter.admit(&self.lease, pid, Instant::now())?;
        require_system()?;
        crate::service::send_sas()
    }
    pub fn stop(&mut self) {
        self.child = None;
        self.lease.clear();
    }
    pub async fn on(&mut self, pid: u32, session: u32) -> Result<(String, [u8; 32], u32)> {
        self.tick_session(session);
        self.lease
            .claim(pid, Instant::now(), crate::service::process_alive)?;
        let result = async {
            ensure!(
                session != 0 && session != u32::MAX,
                "no console user session"
            );
            let token = rand::random();
            if self
                .child
                .as_ref()
                .is_some_and(|c| c.session != session || !c.alive())
            {
                self.child = None;
            }
            if let Some(child) = self.child.as_mut()
                && child.update(&token).await.is_err()
            {
                self.child = None;
            }
            if self.child.is_none() {
                self.child = Some(launch(session, &token).await?);
            }
            // Revalidate the one verified session, never grant another session's helper.
            ensure!(
                crate::session_lock::console_session() == session,
                "console changed during secure grant"
            );
            Ok((pipe_name(session), token, unsafe {
                GetProcessId(self.child.as_ref().unwrap().process.0)
            }))
        }
        .await;
        if result.is_err() {
            self.stop();
        }
        result
    }
    pub fn off(&mut self, pid: u32) {
        if self.lease.release(pid) {
            self.child = None;
        }
    }
    pub fn tick(&mut self) {
        self.tick_session(crate::session_lock::console_session());
    }
    fn tick_session(&mut self, session: u32) {
        if self.lease.expired(Instant::now()) {
            self.child = None;
            self.lease.clear();
            return;
        }
        if let Some(c) = &self.child
            && c.session != session
        {
            self.stop();
        }
    }
}
pub fn pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\SillWindowsSecure-{session}")
}
struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}
fn control_pipe(name: &str) -> Result<NamedPipeServer> {
    unsafe {
        let sddl = crate::vdd::wide("D:P(A;;GA;;;SY)");
        let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor.0,
            None,
        )?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: BOOL(0),
        };
        Ok(ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, &sa as *const _ as *mut _)?)
    }
}
fn helper_pipe(session: u32) -> Result<NamedPipeServer> {
    unsafe {
        let mut user = HANDLE::default();
        WTSQueryUserToken(session, &mut user)?;
        let user = Handle(user);
        let bytes = token_user(user.0)?;
        let user = &*(bytes.as_ptr().cast::<TOKEN_USER>());
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let text = sid.to_string();
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        let sid = text?;
        let sddl = crate::vdd::wide(format!("D:P(A;;GA;;;SY)(A;;0x0012019b;;;{sid})"));
        let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor.0,
            None,
        )?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: BOOL(0),
        };
        Ok(ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(pipe_name(session), &sa as *const _ as *mut _)?)
    }
}
fn open_host_pipe(name: &str) -> Result<NamedPipeClient> {
    unsafe {
        let h = CreateFileW(
            PCWSTR(crate::vdd::wide(name).as_ptr()),
            FILE_READ_DATA.0 | FILE_WRITE_DATA.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )?;
        let h = Handle(h);
        let pipe = NamedPipeClient::from_raw_handle(h.0.0)?;
        std::mem::forget(h);
        Ok(pipe)
    }
}

#[derive(Default)]
struct Held {
    events: HashMap<u64, Vec<NativeInput>>,
}
impl Held {
    fn release(&mut self, session: u64) {
        if !crate::session_lock::own_session()
            .is_ok_and(|s| crate::secure_capture::InputDesktop::matches_input("Winlogon", s))
        {
            self.events.retain(|id, _| session != 0 && *id != session);
            return;
        }
        let sessions = if session == 0 {
            self.events.keys().copied().collect()
        } else {
            vec![session]
        };
        for session in sessions {
            if let Some(events) = self.events.remove(&session) {
                for mut e in events.into_iter().rev() {
                    match &mut e {
                        NativeInput::Key { flags, .. } => *flags |= 2,
                        NativeInput::Mouse { flags, .. } => {
                            *flags = match *flags {
                                2 => 4,
                                8 => 16,
                                _ => continue,
                            }
                        }
                    }
                    let _ = post(&e);
                }
            }
        }
    }
    fn apply(&mut self, session: u64, events: &[NativeInput]) -> Result<()> {
        ensure!(
            session != 0 && (self.events.contains_key(&session) || self.events.len() < 128),
            "secure input session limit"
        );
        for e in events {
            let held = self.events.entry(session).or_default();
            let (up, is_down) = match e {
                NativeInput::Key { vk, scan, flags } => (
                    NativeInput::Key {
                        vk: *vk,
                        scan: *scan,
                        flags: *flags & !2,
                    },
                    flags & 2 == 0,
                ),
                NativeInput::Mouse { flags: 4, .. } => (
                    NativeInput::Mouse {
                        x: 0,
                        y: 0,
                        flags: 2,
                        data: 0,
                    },
                    false,
                ),
                NativeInput::Mouse { flags: 16, .. } => (
                    NativeInput::Mouse {
                        x: 0,
                        y: 0,
                        flags: 8,
                        data: 0,
                    },
                    false,
                ),
                NativeInput::Mouse { flags: 2 | 8, .. } => (
                    match e {
                        NativeInput::Mouse { flags, .. } => NativeInput::Mouse {
                            x: 0,
                            y: 0,
                            flags: *flags,
                            data: 0,
                        },
                        _ => unreachable!(),
                    },
                    true,
                ),
                _ => {
                    post(e)?;
                    continue;
                }
            };
            // Only a release of something owned by this authenticated session.
            if !is_down && !held.contains(&up) {
                continue;
            }
            ensure!(
                held.len() < 512 || !is_down || held.contains(&up),
                "secure held-input limit"
            );
            post(e)?;
            if is_down {
                if !held.contains(&up) {
                    held.push(up);
                }
            } else {
                held.retain(|v| v != &up);
            }
        }
        Ok(())
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        self.release(0);
    }
}
fn post(event: &NativeInput) -> Result<()> {
    let input = match event {
        NativeInput::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(*vk),
                    wScan: *scan,
                    dwFlags: KEYBD_EVENT_FLAGS(*flags),
                    ..Default::default()
                },
            },
        },
        NativeInput::Mouse { x, y, flags, data } => {
            use windows::Win32::UI::WindowsAndMessaging::*;
            let rect = crate::secure_capture::primary_rect()?;
            let (mut x, mut y) = (*x, *y);
            unsafe {
                if *flags & MOUSEEVENTF_MOVE.0 == 0 {
                    // Button/wheel/release events act at the cursor; constrain those too.
                    let mut point = POINT::default();
                    GetCursorPos(&mut point)?;
                    (x, y) = (point.x, point.y);
                }
                x = x.clamp(rect.left, rect.right - 1);
                y = y.clamp(rect.top, rect.bottom - 1);
                let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
                let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
                x = ((i64::from(x) - i64::from(left)) * 65535 / i64::from(width - 1))
                    .clamp(0, 65535) as i32;
                y = ((i64::from(y) - i64::from(top)) * 65535 / i64::from(height - 1))
                    .clamp(0, 65535) as i32;
            }
            let flags = MOUSE_EVENT_FLAGS(*flags)
                | MOUSEEVENTF_MOVE
                | MOUSEEVENTF_ABSOLUTE
                | MOUSEEVENTF_VIRTUALDESK;
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: x,
                        dy: y,
                        mouseData: *data as u32,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
    };
    ensure!(
        crate::secure_capture::InputDesktop::matches_input(
            "Winlogon",
            crate::session_lock::own_session()?
        ),
        "thread desktop does not match live Winlogon input desktop"
    );
    ensure!(
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1,
        "secure SendInput refused"
    );
    Ok(())
}
/// Exactly one pair in one SendInput call; no device key/button is replayed here.
fn dismiss_lock_app(
    desktop: &mut crate::secure_capture::InputDesktop,
    session: u32,
    dismissal: &mut crate::secure_policy::Dismissal,
) -> Result<()> {
    let pair = [false, true].map(|up| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_SPACE,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    });
    desktop.dismiss(session, || {
        // Timestamp the actual SendInput attempt, after all potentially slow checks.
        if !dismissal.take(Instant::now(), true) {
            return Ok(());
        }
        ensure!(
            unsafe { SendInput(&pair, size_of::<INPUT>() as i32) } == 2,
            "LockApp Space refused"
        );
        Ok(())
    })
}

fn service_pid() -> Result<u32> {
    use windows::Win32::System::Services::*;
    struct Sc(SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
    unsafe {
        let manager = Sc(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        let service = Sc(OpenServiceW(
            manager.0,
            windows::core::w!("SillWindowsService"),
            SERVICE_QUERY_STATUS,
        )?);
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0;
        let bytes = std::slice::from_raw_parts_mut(
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            size_of::<SERVICE_STATUS_PROCESS>(),
        );
        QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed)?;
        Ok(status.dwProcessId)
    }
}
/// The unprivileged host authenticates the broker too: a pipe squatter must
/// never supply a fake helper endpoint and receive a tablet's password.
pub fn verify_broker_server(pipe: HANDLE) -> Result<()> {
    unsafe {
        let mut pid = 0;
        let mut session = 0;
        GetNamedPipeServerProcessId(pipe, &mut pid)?;
        GetNamedPipeServerSessionId(pipe, &mut session)?;
        ensure!(
            session == 0 && pid != 0 && service_pid()? == pid,
            "secure broker is not SillWindowsService"
        );
    }
    Ok(())
}
fn verify_helper_server(pipe: HANDLE, expected: u32) -> Result<()> {
    unsafe {
        let mut pid = 0;
        let mut session = 0;
        GetNamedPipeServerProcessId(pipe, &mut pid)?;
        GetNamedPipeServerSessionId(pipe, &mut session)?;
        ensure!(
            pid != 0 && pid == expected && session == crate::session_lock::own_session()?,
            "secure helper server mismatch"
        );
    }
    Ok(())
}
/// Hidden subcommand. The service-written pipe is the only source of the secret.
pub fn helper() -> Result<()> {
    require_system()?;
    let session = crate::session_lock::own_session()?;
    ensure!(
        session != 0 && session == crate::session_lock::console_session(),
        "helper requires active console session"
    );
    crate::capture::initialize()?;
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let name = std::env::var("SILL_SECURE_CONTROL")?;
            let mut control = open_host_pipe(&name)?;
            verify_broker_server(HANDLE(control.as_raw_handle()))?;
            let mut first = [0; 32];
            control.read_exact(&mut first).await?;
            let token = Arc::new(Mutex::new(first));
            control.write_u8(protocol::ACK).await?;
            let updates = token.clone();
            tokio::spawn(async move {
                loop {
                    let mut next = [0; 32];
                    if control.read_exact(&mut next).await.is_err() {
                        std::process::exit(0);
                    }
                    *updates.lock().unwrap() = next;
                    if control.write_u8(protocol::ACK).await.is_err() {
                        std::process::exit(0);
                    }
                }
            });
            let mut pipe = helper_pipe(session)?;
            let mut desktop = crate::secure_capture::InputDesktop::default();
            let mut capture = crate::secure_capture::Capture::default();
            let mut dismissal = crate::secure_policy::Dismissal::default();
            loop {
                pipe.connect().await?;
                let mut held = Held::default();
                let result: Result<()> = async {
                    verify_client(HANDLE(pipe.as_raw_handle()), session)?;
                    let bytes =
                        tokio::time::timeout(Duration::from_secs(2), protocol::read(&mut pipe, 64))
                            .await??;
                    let Request::Auth(given) = Request::parse(&bytes)? else {
                        anyhow::bail!("secure authentication required");
                    };
                    use subtle::ConstantTimeEq;
                    ensure!(
                        bool::from(given.ct_eq(&*token.lock().unwrap())),
                        "secure authentication failed"
                    );
                    protocol::write(&mut pipe, &[protocol::ACK]).await?;
                    loop {
                        let bytes = tokio::time::timeout(
                            Duration::from_secs(25),
                            protocol::read(&mut pipe, 14 + protocol::MAX_INPUTS * 17),
                        )
                        .await??;
                        // Every tick selects the current input desktop; no UI is made here.
                        let selected = desktop.select(session);
                        let selection_failed = selected.is_err();
                        let permitted = selected.is_ok() && desktop.permitted(session);
                        if selected.is_err() {
                            held.release(0); // Guarded: only posts on live/thread Winlogon.
                        }
                        let changed = selected.unwrap_or(true);
                        if changed || !permitted {
                            held.events.clear();
                            capture.suspend(!changed && desktop.settling());
                        }
                        if desktop.is_default() {
                            held.events.clear(); // Nothing is held on Default.
                        }
                        let reply = match Request::parse(&bytes)? {
                            Request::Auth(_) => anyhow::bail!("duplicate secure authentication"),
                            Request::Release(s) => {
                                held.release(s);
                                vec![protocol::ACK]
                            }
                            Request::Input {
                                session: device,
                                dismiss,
                                events,
                            } => {
                                if desktop.is_default() {
                                    // Only an explicit press/text signal may dismiss; every
                                    // original Default event is discarded.
                                    if dismiss
                                        && device != 0
                                        && permitted
                                        && dismissal.ready(Instant::now())
                                    {
                                        dismiss_lock_app(&mut desktop, session, &mut dismissal)?;
                                        // LockApp animates away now: settle again from scratch.
                                        desktop.reset();
                                        capture.reset();
                                    }
                                    vec![protocol::DEFAULT_INPUT]
                                } else {
                                    if permitted && held.apply(device, &events).is_err() {
                                        held.release(0);
                                        capture.reset();
                                    }
                                    vec![protocol::ACK]
                                }
                            }
                            Request::Poll {
                                width,
                                height,
                                force,
                            } => {
                                let before = desktop.name().to_owned();
                                let settling = !permitted && desktop.settling();
                                let pixels = if permitted {
                                    capture.next(
                                        width,
                                        height,
                                        force,
                                        desktop.is_default(),
                                        desktop.generation(),
                                    )
                                } else {
                                    Err(anyhow::anyhow!(if selection_failed {
                                        "input desktop selection failed before capture"
                                    } else {
                                        "desktop permission check failed before capture"
                                    }))
                                };
                                // A desktop switch during GPU readback must not leak a stale frame.
                                let selected = desktop.select(session);
                                if selected.is_err() {
                                    held.release(0);
                                }
                                let selection_failed = selected.is_err();
                                let changed = selected.unwrap_or(true);
                                // Fresh WTSSessionInfoEx after the final DDA probe, at
                                // release time; cached lock flags cannot authorize pixels.
                                let validation_failure = if !desktop.is_default()
                                    || !pixels.as_ref().is_ok_and(|p| p.is_some())
                                {
                                    None
                                } else if capture.validate_default().is_err() {
                                    Some("Default duplication validation failed")
                                } else if !session_lock::session_reading(session)
                                    .is_ok_and(|r| r == Reading::ScreenLocked)
                                {
                                    Some("Default session lock validation failed")
                                } else {
                                    None
                                };
                                let valid_default = validation_failure.is_none();
                                if !valid_default {
                                    // A fresh unlock/error is also a failed witness: never
                                    // carry its old settle/generation into the next poll.
                                    desktop.reset();
                                }
                                let unavailable =
                                    if selection_failed {
                                        Some("input desktop selection failed after capture")
                                    } else if changed {
                                        Some("input desktop changed during capture")
                                    } else if desktop.name() != before {
                                        Some("input desktop name changed during capture")
                                    } else if !desktop.permitted(session) {
                                        Some(validation_failure.unwrap_or(
                                            "desktop permission check failed after capture",
                                        ))
                                    } else {
                                        validation_failure
                                    };
                                if let Some(reason) = unavailable {
                                    let reason = validation_failure.unwrap_or(reason);
                                    let settling = desktop.settling();
                                    capture.suspend(!changed && valid_default && settling);
                                    held.events.clear();
                                    if settling {
                                        vec![protocol::SETTLING]
                                    } else {
                                        protocol::unavailable(reason)
                                    }
                                } else {
                                    match pixels {
                                        Ok(Some(p)) => p.encode(),
                                        Ok(None) => vec![protocol::EMPTY],
                                        Err(e) => {
                                            if settling {
                                                vec![protocol::SETTLING]
                                            } else {
                                                // Capture errors contain only static checks and
                                                // OS/API diagnostics, never client input/pixels.
                                                protocol::unavailable(&format!("{e:#}"))
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            protocol::write(&mut pipe, &reply),
                        )
                        .await??;
                    }
                }
                .await;
                // A retained injection grant is fatal, never a reconnectable error.
                if result
                    .as_ref()
                    .is_err_and(|e| e.is::<crate::secure_capture::FatalDesktopError>())
                {
                    return result;
                }
                // Never log authentication material or input/passwords.
                held.release(0);
                capture.reset();
                desktop.reset();
                let _ = pipe.disconnect();
            }
        })
}

#[derive(Default)]
pub struct Bridge {
    sas: Mutex<Option<(usize, Snapshot)>>,
    queue: Mutex<protocol::InputQueue>,
    releases: Mutex<std::collections::HashSet<usize>>,
    wake: tokio::sync::Notify,
    latest: Mutex<Option<(Snapshot, u64, Arc<Pixels>)>>,
    size: Mutex<Option<(u32, u32)>>,
    release_pending: std::sync::atomic::AtomicBool,
    refresh: std::sync::atomic::AtomicBool,
}
impl Bridge {
    pub fn sas(&self, session: usize, gate: Snapshot) {
        *self.sas.lock().unwrap() = Some((session, gate));
        self.wake.notify_one();
    }
    pub fn request_frame(&self) {
        self.refresh
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn release(&self) {
        self.release_pending
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake.notify_one();
    }
    pub fn release_session(&self, session: usize) {
        self.queue.lock().unwrap().clear(session);
        self.releases.lock().unwrap().insert(session);
        self.wake.notify_one();
    }
    pub fn input(
        &self,
        session: usize,
        event: crate::payloads::InputEvent,
        gate: Snapshot,
        key_mode: crate::input_policy::KeyMode,
    ) {
        if matches!(&event, crate::payloads::InputEvent::Text { text } if text.len() > protocol::MAX_TEXT_BYTES)
        {
            return;
        }
        let moving = matches!(
            &event,
            crate::payloads::InputEvent::Pointer {
                action: crate::payloads::PointerAction::Move,
                ..
            }
        );
        let accepted = self.queue.lock().unwrap().push(protocol::QueuedInput {
            key_mode,
            session,
            event,
            gate,
        });
        if !accepted && !moving {
            self.release_session(session);
        }
        self.wake.notify_one();
    }
    pub fn size(&self, w: u32, h: u32) {
        let wanted = Some((w.clamp(160, 1920), h.clamp(128, 1200)));
        let mut size = self.size.lock().unwrap();
        if *size != wanted {
            *size = wanted;
            self.request_frame();
        }
    }
    pub fn pixels(&self, gate: Snapshot) -> Option<(u64, Arc<Pixels>)> {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(g, _, _)| *g == gate)
            .map(|(_, n, p)| (*n, p.clone()))
    }
}
async fn exchange(pipe: &mut NamedPipeClient, request: Request) -> Result<Vec<u8>> {
    tokio::time::timeout(Duration::from_secs(2), async {
        protocol::write(pipe, &request.encode()).await?;
        protocol::read(pipe, protocol::MAX_FRAME).await
    })
    .await?
}
fn key_event(vk: u16, down: bool) -> NativeInput {
    unsafe {
        let scan = MapVirtualKeyW((vk & 255) as u32, MAPVK_VK_TO_VSC_EX);
        NativeInput::Key {
            vk: if scan == 0 { vk & 255 } else { 0 },
            scan: scan as u16 & 255,
            flags: if down { 0 } else { 2 }
                | if scan & 0xff00 != 0 || vk & 0x100 != 0 {
                    1
                } else {
                    0
                }
                | if scan != 0 { 8 } else { 0 },
        }
    }
}
pub fn start(host: Arc<crate::session::Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("secure bridge runtime: {e}");
                return;
            }
        };
        runtime.block_on(async {
            let mut pipe: Option<NamedPipeClient> = None;
            let mut next_renew = Instant::now();
            let mut next_try = Instant::now();
            let mut logged = false;
            let mut epoch = host.lock_snapshot().epoch;
            let mut serial = 0;
            let mut translators = HashMap::<usize, protocol::Translator>::new();
            let mut force = true;
            let mut claimed = false;
            while !host.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                let sas = host.secure.sas.lock().unwrap().take();
                if let Some((session, arrived)) = sas {
                    let result = async {
                        ensure!(host.session_paired(session) && host.lock_snapshot() == arrived
                            && arrived.reading != Reading::OffConsole, "SAS client or desktop changed");
                        if crate::secure_policy::sas_needs_secure_on(
                            claimed, pipe.is_some(), Instant::now(), next_renew,
                        ) {
                            crate::service::exchange(&crate::service::Request::SecureOn).await?;
                            claimed = true;
                            next_renew = Instant::now() + Duration::from_secs(5);
                        }
                        ensure!(host.session_paired(session) && host.lock_snapshot() == arrived,
                            "SAS client or desktop changed during lease acquisition");
                        crate::service::exchange(&crate::service::Request::SendSas).await?;
                        Ok::<_, anyhow::Error>(())
                    }.await;
                    match result {
                        Ok(()) => tracing::info!("Ctrl+Alt+Del requested through Sill service"),
                        Err(e) => tracing::warn!("Ctrl+Alt+Del skipped: {e:#}"),
                    }
                }
                let gate = host.lock_snapshot();
                if epoch != gate.epoch {
                    epoch = gate.epoch;
                    translators.clear();
                    force = true;
                    host.secure.latest.lock().unwrap().take();
                    if let Some(p) = &mut pipe {
                        let _ = exchange(p, Request::Release(0)).await;
                    }
                }
                if !host.has_sessions() || !crate::lock_policy::allowed(gate.reading).secure_picture
                {
                    host.secure.latest.lock().unwrap().take();
                    pipe = None;
                    if claimed {
                        let _ = crate::service::exchange(&crate::service::Request::SecureOff).await;
                        claimed = false;
                    }
                    host.secure.queue.lock().unwrap().clear(0);
                    host.secure.releases.lock().unwrap().clear();
                    next_try = Instant::now();
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                let result = async {
                    if (pipe.is_none() && Instant::now() >= next_try)
                        || (pipe.is_some() && Instant::now() >= next_renew)
                    {
                        let grant =
                            crate::service::exchange(&crate::service::Request::SecureOn).await?;
                        claimed = true;
                        next_renew = Instant::now() + Duration::from_secs(5);
                        if pipe.is_none() {
                            let name = grant
                                .secure_pipe
                                .context("service did not return helper pipe")?;
                            let token = grant
                                .secure_token
                                .context("service did not return helper token")?;
                            let helper_pid = grant
                                .secure_pid
                                .context("service did not return helper PID")?;
                            // Helper creation/ACL setup can lag CreateProcessAsUser's return.
                            let start = Instant::now();
                            let mut p = loop {
                                match open_host_pipe(&name) {
                                    Ok(p) => break p,
                                    Err(e) if start.elapsed() < Duration::from_secs(2) => {
                                        let _ = e;
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                    Err(e) => return Err(e),
                                }
                            };
                            verify_helper_server(HANDLE(p.as_raw_handle()), helper_pid)?;
                            ensure!(
                                exchange(&mut p, Request::Auth(token)).await? == [protocol::ACK],
                                "helper authentication reply"
                            );
                            pipe = Some(p);
                            force = true;
                        }
                    }
                    if let Some(p) = &mut pipe {
                        if host
                            .secure
                            .release_pending
                            .swap(false, std::sync::atomic::Ordering::AcqRel)
                        {
                            host.secure.queue.lock().unwrap().clear(0);
                            translators.clear();
                            let _ = exchange(p, Request::Release(0)).await?;
                        }
                        let releases: Vec<_> = host.secure.releases.lock().unwrap().drain().collect();
                        for session in releases {
                            translators.remove(&session);
                            let _ = exchange(p, Request::Release(session as u64)).await?;
                        }
                        let mut batches = std::collections::BTreeMap::<usize, (bool, Vec<NativeInput>)>::new();
                        // Bound work between Polls; each text item fits a native batch.
                        for _ in 0..4 {
                            let Some(input) = host.secure.queue.lock().unwrap().pop() else { break; };
                            if input.gate != gate { continue; }
                            let rect = host.secure.latest.lock().unwrap().as_ref()
                                .filter(|(g, _, _)| *g == input.gate).map(|(_, _, p)| p.rect);
                            if let Some(rect) = rect {
                                let events = translators.entry(input.session)
                                    .or_insert_with(|| protocol::Translator::new(input.key_mode)).translate(&input.event, rect, key_event);
                                if !events.is_empty() {
                                    let (dismiss, batch) = batches.entry(input.session).or_default();
                                    *dismiss |= protocol::dismisses_lock_app(&input.event);
                                    batch.extend(events);
                                }
                            }
                        }
                        'batches: for (session, (dismiss, events)) in batches {
                            for (index, chunk) in events.chunks(protocol::MAX_INPUTS).enumerate() {
                                if gate != host.lock_snapshot() || !host.session_paired(session) { break; }
                                let reply = exchange(p, Request::Input { session: session as u64, dismiss: dismiss && index == 0, events: chunk.to_vec() }).await?;
                                if reply == [protocol::DEFAULT_INPUT] {
                                    translators.clear();
                                    host.secure.queue.lock().unwrap().clear(0);
                                    break 'batches;
                                }
                                ensure!(reply == [protocol::ACK], "helper input reply");
                            }
                        }
                        let (width, height) =
                            host.secure.size.lock().unwrap().unwrap_or((1280, 800));
                        force |= host.secure.refresh.swap(false, std::sync::atomic::Ordering::AcqRel);
                        let reply = exchange(
                            p,
                            Request::Poll {
                                width,
                                height,
                                force,
                            },
                        )
                        .await?;
                        match reply.first() {
                            Some(&protocol::FRAME) => {
                                logged = false;
                                let pixels = Pixels::parse(&reply)?;
                                if host.lock_snapshot() == gate {
                                    serial += 1;
                                    *host.secure.latest.lock().unwrap() =
                                        Some((gate, serial, Arc::new(pixels)));
                                }
                                force = false;
                            }
                            Some(&protocol::EMPTY) => {
                                ensure!(reply.len() == 1, "helper empty reply length");
                            }
                            Some(&protocol::UNAVAILABLE) | Some(&protocol::SETTLING) => {
                                // Validate even during a logged outage: no malformed/trailing
                                // diagnostics may bypass the strict private protocol.
                                let reason = if reply.first() == Some(&protocol::UNAVAILABLE) {
                                    protocol::unavailable_reason(&reply)?
                                } else {
                                    ensure!(reply.len() == 1, "helper settling reply length");
                                    None
                                };
                                if reply.first() == Some(&protocol::UNAVAILABLE) && !logged {
                                    logged = true;
                                    if let Some(reason) = reason {
                                        tracing::warn!("Secure desktop duplication unavailable; streaming a black placeholder. Reason: {reason}");
                                    } else {
                                        tracing::warn!("Secure desktop duplication unavailable; streaming a black placeholder.");
                                    }
                                }
                                translators.clear();
                                host.secure.latest.lock().unwrap().take();
                                force = true;
                            }
                            _ => anyhow::bail!("invalid helper reply"),
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if let Err(e) = result {
                    pipe = None;
                    translators.clear();
                    host.secure.latest.lock().unwrap().take();
                    next_try = Instant::now() + Duration::from_millis(250);
                    if !logged {
                        logged = true;
                        tracing::warn!(
                            "Secure helper unavailable; streaming a black placeholder: {e:#}"
                        );
                    }
                }
                if !host.secure.queue.lock().unwrap().is_empty() && pipe.is_some() {
                    tokio::task::yield_now().await;
                    continue;
                }
                tokio::select! {
                    _ = host.secure.wake.notified() => {},
                    _ = tokio::time::sleep(Duration::from_millis(34)) => {},
                }
            }
            if let Some(p) = &mut pipe {
                let _ = exchange(p, Request::Release(0)).await;
            }
            if claimed {
                let _ = crate::service::exchange(&crate::service::Request::SecureOff).await;
            }
        });
    })
}
