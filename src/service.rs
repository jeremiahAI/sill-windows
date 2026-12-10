//! Privileged broker: display management in session 0, secure capture/input in
//! a leased SYSTEM child on the active console. Never loads user identity.
use crate::vdd::Mode;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
pub const NAME: &str = "SillWindowsService";
pub const PIPE: &str = r"\\.\pipe\SillWindowsService";
pub const MAX_LINE: usize = 1024;
pub const IDLE: Duration = Duration::from_secs(30);
/// Called only by the LocalSystem broker after checking its authenticated lease.
#[cfg(windows)]
pub(crate) fn send_sas() -> Result<()> {
    use anyhow::Context;
    use windows::{
        Win32::{Foundation::FreeLibrary, System::LibraryLoader::*},
        core::{BOOL, s, w},
    };
    ensure!(
        matches!(crate::install::software_sas_policy()?, Some(1 | 3)),
        "SoftwareSASGeneration policy does not allow services (expected DWORD 1 or 3); rerun Sill install as Administrator"
    );
    unsafe {
        // System32-only search: never load a DLL from the working directory/PATH.
        let module = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .context("SAS unavailable: could not load System32\\sas.dll")?;
        struct Library(windows::Win32::Foundation::HMODULE);
        impl Drop for Library {
            fn drop(&mut self) {
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
            }
        }
        let library = Library(module);
        let address = GetProcAddress(library.0, s!("SendSAS"))
            .context("SAS unavailable: sas.dll has no SendSAS export")?;
        let send: unsafe extern "system" fn(BOOL) = std::mem::transmute(address);
        send(BOOL(0)); // VOID API: success acknowledges the call, not the desktop transition.
    }
    Ok(())
}
/// False only when the process has certainly exited; unknown counts as alive.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_TIMEOUT},
        System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
    };
    unsafe {
        match OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        ) {
            Ok(process) => {
                let running = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(process);
                running
            }
            Err(e) => e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    DisplayOn { width: u32, height: u32, fps: u32 },
    DisplayOff,
    SecureOn,
    SecureOff,
    SendSas,
    Status,
    Version,
}
impl Request {
    pub fn on(mode: Mode) -> Self {
        Self::DisplayOn {
            width: mode.width,
            height: mode.height,
            fps: mode.fps,
        }
    }
    pub fn parse(line: &[u8]) -> Result<Self> {
        ensure!(
            line.len() <= MAX_LINE && line.ends_with(b"\n"),
            "request must be one JSON line (at most 1024 bytes)"
        );
        let request: Self = serde_json::from_slice(line)?;
        let object: serde_json::Value = serde_json::from_slice(line)?;
        let object = object
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("request must be an object"))?;
        let keys: &[&str] = match request {
            Self::DisplayOn { .. } => &["command", "width", "height", "fps"],
            _ => &["command"],
        };
        ensure!(
            object.len() == keys.len() && object.keys().all(|key| keys.contains(&key.as_str())),
            "unknown or missing request fields"
        );
        if let Self::DisplayOn { width, height, fps } = request {
            ensure!(
                Mode { width, height, fps }.valid(),
                "display bounds 800..4096, rate 60 or 120 required"
            );
        }
        Ok(request)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub ok: bool,
    pub version: u32,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure_pipe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure_token: Option<[u8; 32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure_pid: Option<u32>,
}
impl Response {
    pub fn line(&self) -> Result<Vec<u8>> {
        let mut b = serde_json::to_vec(self)?;
        b.push(b'\n');
        Ok(b)
    }
}
/// One staging owner per machine. Android listeners share the host's source;
/// a second dev/installed host must not turn off the first host's monitor.
#[derive(Default, Debug)]
pub struct Lease {
    owner: Option<u32>,
    seen: Option<Instant>,
}
impl Lease {
    /// `owner_alive` lets a new host take over at once from a host that has exited,
    /// instead of waiting out the idle timeout.
    pub fn claim(
        &mut self,
        pid: u32,
        now: Instant,
        owner_alive: impl FnOnce(u32) -> bool,
    ) -> Result<()> {
        if let Some(owner) = self.owner
            && owner != pid
            && !owner_alive(owner)
        {
            self.clear();
        }
        ensure!(
            pid != 0 && (self.owner.is_none() || self.owner == Some(pid) || self.expired(now)),
            "virtual display is in use by another host"
        );
        self.owner = Some(pid);
        self.seen = Some(now);
        Ok(())
    }
    pub fn owns(&self, pid: u32) -> bool {
        self.owner == Some(pid)
    }
    pub fn release(&mut self, pid: u32) -> bool {
        if self.owner == Some(pid) {
            self.clear();
            true
        } else {
            false
        }
    }
    pub fn clear(&mut self) {
        self.owner = None;
        self.seen = None;
    }
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.seen
            .map(|t| IDLE.saturating_sub(now.saturating_duration_since(t)))
    }
    pub fn expired(&self, now: Instant) -> bool {
        self.seen
            .is_some_and(|t| now.saturating_duration_since(t) >= IDLE)
    }
}
/// Machine-wide limit: lease renewals, releases and changes of owner must not reset it.
#[derive(Default)]
pub struct SasLimiter(Option<Instant>);
impl SasLimiter {
    pub fn admit(&mut self, lease: &Lease, pid: u32, now: Instant) -> Result<()> {
        ensure!(
            lease.owns(pid) && !lease.expired(now),
            "SAS requires the current secure host lease"
        );
        ensure!(
            self.0
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1)),
            "SAS rate limited to one request per second"
        );
        self.0 = Some(now);
        Ok(())
    }
}
#[cfg(windows)]
mod platform {
    use super::*;
    use anyhow::Context;
    use std::{
        os::windows::io::AsRawHandle,
        sync::atomic::{AtomicBool, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::{NamedPipeClient, ServerOptions},
    };
    use windows::{
        Win32::{
            Foundation::*,
            Security::{Authorization::*, *},
            Storage::FileSystem::*,
            System::{Pipes::*, Services::*},
        },
        core::{PCWSTR, PWSTR, w},
    };
    static STOP: AtomicBool = AtomicBool::new(false);
    fn open_client() -> std::io::Result<NamedPipeClient> {
        // Data-only access: no generic-write/create-instance privilege, and the
        // server may identify but never impersonate this caller.
        unsafe {
            let handle = CreateFileW(
                PCWSTR(crate::vdd::wide(PIPE).as_ptr()),
                FILE_READ_DATA.0 | FILE_WRITE_DATA.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
            let handle = crate::secure::Handle(handle);
            let pipe = NamedPipeClient::from_raw_handle(handle.0.0)?;
            std::mem::forget(handle);
            Ok(pipe)
        }
    }
    pub async fn exchange(request: &Request) -> Result<Response> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let start = Instant::now();
            let mut pipe =
                loop {
                    match open_client() {
                        Ok(p) => break p,
                        Err(e)
                            if e.raw_os_error() == Some(231)
                                && start.elapsed() < Duration::from_secs(2) =>
                        {
                            tokio::time::sleep(Duration::from_millis(25)).await
                        }
                        Err(e) => return Err(e).context(
                            "Sill service unavailable; run sill-windows install as Administrator",
                        ),
                    }
                };
            if matches!(
                request,
                Request::SecureOn | Request::SecureOff | Request::SendSas
            ) {
                crate::secure::verify_broker_server(HANDLE(pipe.as_raw_handle()))?;
            }
            // Do not allow a client-side pipe open to impersonate this host.
            let mut bytes = serde_json::to_vec(request)?;
            bytes.push(b'\n');
            pipe.write_all(&bytes).await?;
            let mut bytes = Vec::new();
            loop {
                let b = pipe.read_u8().await?;
                bytes.push(b);
                ensure!(bytes.len() <= MAX_LINE, "service response too large");
                if b == b'\n' {
                    break;
                }
            }
            let response: Response = serde_json::from_slice(&bytes)?;
            ensure!(
                response.version == 1,
                "Sill service version mismatch; reinstall Sill"
            );
            ensure!(
                response.ok,
                "{}",
                response
                    .note
                    .as_deref()
                    .unwrap_or("Sill display service failed")
            );
            Ok(response)
        })
        .await
        .context("Sill display service timed out")?
    }
    struct Descriptor(PSECURITY_DESCRIPTOR);
    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    fn pipe() -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        unsafe {
            let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)"),
                SDDL_REVISION_1,
                &mut descriptor.0,
                None,
            )?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0.0,
                bInheritHandle: windows::core::BOOL(0),
            };
            // One instance, kept open across requests; first-instance prevents
            // silently coexisting with a pipe squatter. Remote clients refused.
            Ok(ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(PIPE, &attributes as *const _ as *mut _)?)
        }
    }
    struct Broker {
        lease: Lease,
        mode: Option<Mode>,
        secure: crate::secure::Keeper,
        sas: SasLimiter,
    }
    impl Broker {
        fn response(&self, note: Option<String>) -> Response {
            let device = crate::vdd::device_name();
            Response {
                ok: note.is_none() && device.is_ok(),
                version: 1,
                enabled: self.mode.is_some(),
                device: device.as_ref().ok().cloned(),
                mode: self.mode,
                secure_pipe: None,
                secure_token: None,
                secure_pid: None,
                note: note.or_else(|| device.err().map(|e| e.to_string())),
            }
        }
        fn off(&mut self) -> Result<()> {
            crate::vdd::set_enabled(false)?;
            self.mode = None;
            self.lease.clear();
            Ok(())
        }
        async fn handle(
            &mut self,
            pid: u32,
            session: Option<u32>,
            request: Request,
        ) -> Result<Response> {
            match request {
                Request::DisplayOn { width, height, fps } => {
                    self.lease.claim(pid, Instant::now(), process_alive)?;
                    let wanted = Mode { width, height, fps };
                    if self.mode.is_none_or(|m| !m.contains(wanted)) {
                        let mode = self.mode.map_or(wanted, |m| m.grow(wanted));
                        // Only DriverEntry/initpath + DeviceAdd/loadSettings read
                        // the new config safely. Never connect to the driver pipe.
                        crate::vdd::write_config(mode)?;
                        let result = (|| -> Result<()> {
                            if self.mode.is_some() {
                                crate::vdd::set_enabled(false)?;
                            }
                            crate::vdd::set_enabled(true)
                        })();
                        if let Err(e) = result {
                            let _ = self.off();
                            return Err(e);
                        }
                        self.mode = Some(mode);
                    }
                    // A driver removed out of band is a real error, not availability.
                    let _ = crate::vdd::device_name()?;
                    // Start the renewed lease after the potentially slow PnP
                    // operation as well as claiming ownership before it.
                    self.lease.claim(pid, Instant::now(), process_alive)?;
                }
                Request::DisplayOff => {
                    if self.lease.owns(pid) {
                        self.off()?;
                    }
                }
                Request::SecureOn => {
                    let (pipe, token, helper_pid) = self
                        .secure
                        .on(pid, session.context("missing verified session")?)
                        .await?;
                    return Ok(Response {
                        ok: true,
                        version: 1,
                        enabled: self.mode.is_some(),
                        device: None,
                        mode: self.mode,
                        note: None,
                        secure_pipe: Some(pipe),
                        secure_token: Some(token),
                        secure_pid: Some(helper_pid),
                    });
                }
                Request::SecureOff => {
                    self.secure.off(pid);
                    return Ok(Response {
                        ok: true,
                        version: 1,
                        enabled: self.mode.is_some(),
                        device: None,
                        mode: self.mode,
                        note: None,
                        secure_pipe: None,
                        secure_token: None,
                        secure_pid: None,
                    });
                }
                Request::SendSas => {
                    self.secure.sas(pid, &mut self.sas)?;
                    // SAS does not depend on a virtual display being installed/enabled.
                    return Ok(Response {
                        ok: true,
                        version: 1,
                        enabled: self.mode.is_some(),
                        device: None,
                        mode: self.mode,
                        note: None,
                        secure_pipe: None,
                        secure_token: None,
                        secure_pid: None,
                    });
                }
                Request::Status | Request::Version => {}
            }
            Ok(self.response(None))
        }
    }
    impl Drop for Broker {
        fn drop(&mut self) {
            self.secure.stop();
            let _ = crate::vdd::set_enabled(false);
        }
    }
    async fn serve(handle: SERVICE_STATUS_HANDLE) -> Result<()> {
        let mut broker = Broker {
            lease: Lease::default(),
            mode: None,
            secure: crate::secure::Keeper::default(),
            sas: SasLimiter::default(),
        };
        let mut cleanup_pending = true; // boot / recovery of a killed service
        let mut server = pipe()?;
        report(handle, SERVICE_RUNNING, 0)?;
        while !STOP.load(Ordering::Acquire) {
            broker.secure.tick();
            if cleanup_pending || broker.lease.expired(Instant::now()) {
                match broker.off() {
                    Ok(()) => cleanup_pending = false,
                    Err(e) => {
                        tracing::warn!("virtual display cleanup will retry: {e:#}");
                        cleanup_pending = true;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            match tokio::time::timeout(
                broker
                    .lease
                    .remaining(Instant::now())
                    .unwrap_or(IDLE)
                    .min(Duration::from_secs(1)),
                server.connect(),
            )
            .await
            {
                Err(_) => continue,
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!("service pipe connect: {e}");
                    let _ = server.disconnect();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            }
            let result = tokio::time::timeout(
                broker
                    .lease
                    .remaining(Instant::now())
                    .unwrap_or(IDLE)
                    .min(Duration::from_secs(2)),
                async {
                    let mut pid = 0;
                    unsafe {
                        GetNamedPipeClientProcessId(HANDLE(server.as_raw_handle()), &mut pid)?;
                    }
                    let mut bytes = Vec::new();
                    loop {
                        let byte = server.read_u8().await?;
                        bytes.push(byte);
                        ensure!(bytes.len() <= MAX_LINE, "request too large");
                        if byte == b'\n' {
                            break;
                        }
                    }
                    let request = Request::parse(&bytes)?;
                    let mut session = None;
                    if matches!(
                        request,
                        Request::SecureOn | Request::SecureOff | Request::SendSas
                    ) {
                        let (verified_pid, verified_session) = crate::secure::verify_client(
                            HANDLE(server.as_raw_handle()),
                            crate::session_lock::console_session(),
                        )?;
                        ensure!(verified_pid == pid, "client PID changed");
                        session = Some(verified_session);
                    }
                    Ok::<_, anyhow::Error>((pid, session, request))
                },
            )
            .await;
            let response = match result {
                Ok(Ok((_pid, _session, ref request)))
                    if cleanup_pending
                        && !matches!(
                            request,
                            Request::SecureOn | Request::SecureOff | Request::SendSas
                        ) =>
                {
                    broker.response(Some("driver cleanup pending; retry".into()))
                }
                Ok(Ok((pid, session, request))) => match broker.handle(pid, session, request).await
                {
                    Ok(r) => r,
                    Err(e) => broker.response(Some(format!("{e:#}"))),
                },
                Ok(Err(e)) => broker.response(Some(e.to_string())),
                Err(_) => broker.response(Some("request timed out".into())),
            };
            let _ = tokio::time::timeout(
                broker
                    .lease
                    .remaining(Instant::now())
                    .unwrap_or(IDLE)
                    .min(Duration::from_secs(1)),
                async {
                    server.write_all(&response.line()?).await?;
                    // Disconnect discards unread pipe bytes. The client closes
                    // after reading LF; bound the drain wait with this timeout.
                    let _ = server.read(&mut [0u8; 1]).await;
                    Ok::<_, anyhow::Error>(())
                },
            )
            .await;
            let _ = server.disconnect();
        }
        broker.secure.stop();
        report(handle, SERVICE_STOP_PENDING, 0)?;
        broker.off()?;
        Ok(())
    }
    fn report(
        handle: SERVICE_STATUS_HANDLE,
        state: SERVICE_STATUS_CURRENT_STATE,
        exit: u32,
    ) -> Result<()> {
        unsafe {
            SetServiceStatus(
                handle,
                &SERVICE_STATUS {
                    dwServiceType: SERVICE_WIN32_OWN_PROCESS,
                    dwCurrentState: state,
                    dwControlsAccepted: if state == SERVICE_RUNNING {
                        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
                    } else {
                        0
                    },
                    dwWin32ExitCode: exit,
                    dwCheckPoint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING
                    {
                        1
                    } else {
                        0
                    },
                    dwWaitHint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
                        20000
                    } else {
                        0
                    },
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    }
    unsafe extern "system" fn control(code: u32) {
        if code == SERVICE_CONTROL_STOP || code == SERVICE_CONTROL_SHUTDOWN {
            STOP.store(true, Ordering::Release);
        }
    }
    unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
        let result = std::panic::catch_unwind(|| -> Result<()> {
            let handle =
                unsafe { RegisterServiceCtrlHandlerW(w!("SillWindowsService"), Some(control))? };
            report(handle, SERVICE_START_PENDING, 0)?;
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("service runtime")
                .and_then(|rt| rt.block_on(serve(handle)));
            // Also executed after initialization errors; never leave a boot display behind.
            let _ = crate::vdd::set_enabled(false);
            let _ = report(handle, SERVICE_STOPPED, if result.is_ok() { 0 } else { 1 });
            result
        });
        if !matches!(result, Ok(Ok(()))) {
            let _ = crate::vdd::set_enabled(false);
        }
    }
    pub fn run() -> Result<()> {
        STOP.store(false, Ordering::Release);
        let name = crate::vdd::wide(NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(name.as_ptr() as *mut _),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR::null(),
                lpServiceProc: None,
            },
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())?;
        }
        Ok(())
    }
}
#[cfg(windows)]
pub use platform::*;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protocol_roundtrip_and_rejection() {
        for r in [
            Request::on(Mode {
                width: 2266,
                height: 2266,
                fps: 120,
            }),
            Request::Status,
            Request::Version,
            Request::DisplayOff,
            Request::SecureOn,
            Request::SecureOff,
            Request::SendSas,
        ] {
            let line = format!("{}\n", serde_json::to_string(&r).unwrap());
            assert_eq!(Request::parse(line.as_bytes()).unwrap(), r);
        }
        for bad in [
            "{\"command\":\"display_on\",\"width\":0,\"height\":800,\"fps\":60}\n",
            "{\"command\":\"status\",\"path\":\"x\"}\n",
            "{\"command\":\"status\"}",
            "{\"command\":\"status\"}\n{}\n",
        ] {
            assert!(Request::parse(bad.as_bytes()).is_err());
        }
        assert!(Request::parse(&vec![b'x'; 1025]).is_err());
        let r = Response {
            ok: true,
            version: 1,
            enabled: false,
            device: Some(r"ROOT\DISPLAY\0000".into()),
            mode: None,
            note: None,
            secure_pipe: None,
            secure_token: None,
            secure_pid: None,
        };
        assert_eq!(
            serde_json::from_slice::<Response>(&r.line().unwrap()).unwrap(),
            r
        );
    }
    #[test]
    fn sas_encoding_is_strict_and_uses_versioned_reply() {
        assert_eq!(
            serde_json::to_string(&Request::SendSas).unwrap(),
            r#"{"command":"send_sas"}"#
        );
        for bad in [
            "{\"command\":\"send_sas\",\"pid\":42}\n",
            "{\"command\":\"send_sas\",\"as_user\":true}\n",
            "{\"command\":\"send_sas\"}",
            "{\"command\":\"send_sas\"}\n{}\n",
        ] {
            assert!(Request::parse(bad.as_bytes()).is_err());
        }
        for note in [
            None,
            Some("SoftwareSASGeneration policy does not allow services".to_owned()),
        ] {
            let response = Response {
                ok: note.is_none(),
                version: 1,
                enabled: false,
                device: None,
                mode: None,
                note,
                secure_pipe: None,
                secure_token: None,
                secure_pid: None,
            };
            assert_eq!(
                serde_json::from_slice::<Response>(&response.line().unwrap()).unwrap(),
                response
            );
            assert!(
                !String::from_utf8(response.line().unwrap())
                    .unwrap()
                    .contains("secure_token")
            );
        }
    }
    #[test]
    fn sas_repeated_presses_are_rate_limited_across_lease_changes() {
        use crate::{
            input_policy::{CadAction, CadChord},
            payloads::InputEvent,
        };
        let mut limiter = SasLimiter::default();
        let mut lease = Lease::default();
        let now = Instant::now();
        assert!(limiter.admit(&lease, 10, now).is_err());
        lease.claim(10, now, |_| true).unwrap();
        assert!(limiter.admit(&lease, 11, now).is_err());
        let mut chord = CadChord::default();
        for (ms, permitted) in [(0, true), (999, false), (1000, true)] {
            assert_eq!(
                chord.filter(
                    &InputEvent::Key {
                        hid_usage: 0x4c,
                        down: true,
                        modifiers: (1 << 18) | (1 << 19)
                    },
                    true
                ),
                CadAction::Request
            );
            assert_eq!(
                limiter
                    .admit(&lease, 10, now + Duration::from_millis(ms))
                    .is_ok(),
                permitted
            );
            assert_eq!(
                chord.filter(
                    &InputEvent::Key {
                        hid_usage: 0x4c,
                        down: false,
                        modifiers: 0
                    },
                    true
                ),
                CadAction::Swallow
            );
        }
        assert!(lease.release(10));
        lease
            .claim(11, now + Duration::from_millis(1100), |_| true)
            .unwrap();
        assert!(
            limiter
                .admit(&lease, 11, now + Duration::from_millis(1100))
                .is_err()
        );
        assert!(
            limiter
                .admit(&lease, 11, now + Duration::from_secs(2))
                .is_ok()
        );
        assert!(
            limiter
                .admit(&lease, 11, now + IDLE + Duration::from_secs(2))
                .is_err()
        );
    }
    #[test]
    fn lease_timeout_heartbeat_and_ownership() {
        let mut lease = Lease::default();
        let now = Instant::now();
        assert!(!lease.expired(now));
        lease.claim(10, now, |_| true).unwrap();
        assert!(!lease.expired(now + Duration::from_secs(29)));
        assert_eq!(
            lease.remaining(now + Duration::from_secs(29)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            lease.remaining(now + Duration::from_secs(31)),
            Some(Duration::ZERO)
        );
        assert!(lease.expired(now + IDLE));
        assert!(
            lease
                .claim(11, now + Duration::from_secs(1), |_| true)
                .is_err()
        );
        assert!(lease.owns(10));
        assert!(!lease.owns(11));
        assert!(!lease.release(11));
        lease
            .claim(10, now + Duration::from_secs(20), |_| true)
            .unwrap();
        assert!(!lease.expired(now + IDLE));
        lease
            .claim(11, now + Duration::from_secs(50), |_| true)
            .unwrap();
        assert!(!lease.release(10));
        assert!(lease.release(11));
        assert!(!lease.expired(now + Duration::from_secs(100)));
    }
    #[test]
    fn lease_passes_at_once_from_an_exited_host() {
        let mut lease = Lease::default();
        let now = Instant::now();
        lease.claim(10, now, |_| true).unwrap();
        // A live owner keeps the lease.
        assert!(lease.claim(11, now, |_| true).is_err());
        assert!(lease.owns(10));
        // An exited owner hands it over without waiting for IDLE.
        lease
            .claim(11, now + Duration::from_secs(1), |owner| owner != 10)
            .unwrap();
        assert!(lease.owns(11));
        // Its own heartbeat never asks about itself.
        lease
            .claim(11, now + Duration::from_secs(2), |_| {
                panic!("asked about the claimer")
            })
            .unwrap();
    }
}
