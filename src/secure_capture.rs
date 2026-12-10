//! Desktop Duplication in the SYSTEM helper. Never WGC and never MttVDD.
use crate::{
    capture::Device,
    encoder::Converter,
    lock_policy::Reading,
    secure_policy::{self, FrameGuard, FrameRelease},
    secure_protocol::{Pixels, Rect},
    session_lock,
};
use anyhow::{Context, Result, ensure};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::*,
        },
        System::StationsAndDesktops::*,
    },
    core::Interface,
};
/// A temporary injection grant could not be revoked; the helper must exit.
#[derive(Debug)]
pub struct FatalDesktopError;
impl std::fmt::Display for FatalDesktopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot leave temporary Default input grant")
    }
}
impl std::error::Error for FatalDesktopError {}

struct Desktop(HDESK);
impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}
#[derive(Default)]
pub struct InputDesktop {
    desktop: Option<Desktop>,
    home: Option<HDESK>, // borrowed startup desktop; never closed by us
    name: String,
    reading: Option<Reading>,
    lock_app: secure_policy::LockApp,
    generation: u64,
}
impl InputDesktop {
    pub fn reset(&mut self) {
        self.name.clear();
        self.reading = None;
        self.lock_app.reset();
        self.generation = self.generation.wrapping_add(1);
        // Leave the selected desktop before closing its handle.
        if let Some(home) = self.home {
            unsafe {
                let _ = SetThreadDesktop(home);
            }
        }
        self.desktop = None;
    }
    pub fn select(&mut self, session: u32) -> Result<bool> {
        let result = self.select_inner(session);
        if result.is_err() {
            self.reset();
        }
        result
    }
    fn select_inner(&mut self, session: u32) -> Result<bool> {
        unsafe {
            self.home.get_or_insert(GetThreadDesktop(
                windows::Win32::System::Threading::GetCurrentThreadId(),
            )?);
            // Read the name before requesting any injection rights.
            let next = Desktop(OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_READOBJECTS,
            )?);
            let name = session_lock::desktop_name(next.0)?;
            let changed = !self.name.eq_ignore_ascii_case(&name);
            self.reading = Some(session_lock::session_reading(session)?); // once per input batch
            if changed || self.desktop.is_none() {
                if name.eq_ignore_ascii_case("Winlogon") {
                    let input = open_for_input("Winlogon")?;
                    SetThreadDesktop(input.0)?;
                    self.desktop = Some(input);
                } else if name.eq_ignore_ascii_case("Default") {
                    // DDA/LockApp inspection only: no JOURNALPLAYBACK on this handle.
                    SetThreadDesktop(next.0)?;
                    self.desktop = Some(next);
                } else {
                    self.reset();
                }
            }
            self.name = name;
            if changed {
                self.lock_app.reset();
                self.generation = self.generation.wrapping_add(1);
            }
            self.observe_default(session);
            Ok(changed)
        }
    }
    fn observe_default(&mut self, session: u32) {
        let locked = self.is_default()
            && session_lock::console_session() == session
            && self.reading == Some(Reading::ScreenLocked);
        if !self.lock_app.observe(
            locked,
            locked && lock_app_covers_screen(session),
            Instant::now(),
        ) {
            // Pending Default frames cannot survive a failed check or an observation gap.
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn permitted(&mut self, session: u32) -> bool {
        if session_lock::console_session() != session {
            self.lock_app.reset();
            return false;
        }
        if self.name.eq_ignore_ascii_case("Winlogon") {
            return self.reading.is_some_and(|r| r != Reading::OffConsole);
        }
        if !self.is_default() || self.reading != Some(Reading::ScreenLocked) {
            self.lock_app.reset();
            return false;
        }
        self.lock_app.permitted(Instant::now())
    }
    pub fn settling(&mut self) -> bool {
        self.is_default() && self.lock_app.settling(Instant::now())
    }
    pub fn is_default(&self) -> bool {
        self.name.eq_ignore_ascii_case("Default")
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Only the synthetic Space pair may execute under this temporary grant.
    /// Refresh WTS again after attaching the grant, immediately before the final check.
    pub fn dismiss(&mut self, session: u32, send: impl FnOnce() -> Result<()>) -> Result<()> {
        let result = self.dismiss_inner(session, send);
        if result.as_ref().is_err_and(|e| !e.is::<FatalDesktopError>()) {
            self.reset();
        }
        result
    }
    fn dismiss_inner(&mut self, session: u32, send: impl FnOnce() -> Result<()>) -> Result<()> {
        ensure!(
            self.is_default() && self.permitted(session),
            "LockApp not settled"
        );
        let grant = open_for_input("Default")?;
        unsafe {
            SetThreadDesktop(grant.0)?;
        }
        // Keep all fallible validation inside this closure so every failure first
        // revokes the grant. Never return early while still attached to it.
        let result = (|| {
            self.reading = Some(session_lock::session_reading(session)?);
            self.observe_default(session);
            ensure!(
                self.permitted(session) && Self::matches_input("Default", session),
                "LockApp changed before dismissal"
            );
            send()
        })();
        // Leave the grant before closing it. A failed home switch must fall back
        // to the retained capture-only handle, without resetting/dropping it.
        let home = self
            .home
            .context("startup desktop")
            .and_then(|home| unsafe { SetThreadDesktop(home) }.map_err(anyhow::Error::from));
        let capture = || {
            self.desktop
                .as_ref()
                .context("capture desktop")
                .and_then(|d| unsafe { SetThreadDesktop(d.0) }.map_err(anyhow::Error::from))
        };
        if home.is_err() && capture().is_err() {
            // CloseDesktop would fail with ERROR_BUSY. Retain the handle until
            // process exit; this typed error bypasses the helper reconnect loop.
            std::mem::forget(grant);
            return Err(FatalDesktopError.into());
        }
        drop(grant);
        capture()?;
        result
    }
    /// Lightweight per-SendInput guard, with no WTS RPC or process opens.
    pub fn matches_input(expected: &str, session: u32) -> bool {
        unsafe {
            if session_lock::console_session() != session {
                return false;
            }
            let Ok(live) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
            else {
                return false;
            };
            let live = Desktop(live);
            let Ok(thread) =
                GetThreadDesktop(windows::Win32::System::Threading::GetCurrentThreadId())
            else {
                return false;
            };
            let Ok(name) = session_lock::desktop_name(live.0) else {
                return false;
            };
            name.eq_ignore_ascii_case(expected)
                && session_lock::desktop_name(thread).is_ok_and(|n| n.eq_ignore_ascii_case(&name))
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
}
fn open_for_input(expected: &str) -> Result<Desktop> {
    unsafe {
        // Name first with read-only access; verify again after opening the grant.
        let read = Desktop(OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_READOBJECTS,
        )?);
        ensure!(
            session_lock::desktop_name(read.0)?.eq_ignore_ascii_case(expected),
            "input desktop changed"
        );
        let desktop = Desktop(OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(
                DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_JOURNALPLAYBACK.0,
            ),
        )?);
        ensure!(
            session_lock::desktop_name(desktop.0)?.eq_ignore_ascii_case(expected),
            "input desktop changed"
        );
        Ok(desktop)
    }
}
impl Drop for InputDesktop {
    fn drop(&mut self) {
        self.reset();
    }
}
struct Duplication {
    device: Device,
    output: IDXGIOutput1,
    duplication: IDXGIOutputDuplication,
    rect: Rect,
    converter: Option<Converter>,
    size: (u32, u32),
    last_texture: Option<ID3D11Texture2D>,
    requested: (u32, u32),
    staging: Option<ID3D11Texture2D>,
    dirty: bool,
}
impl Duplication {
    fn new() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            for i in 0..64 {
                let adapter = match factory.EnumAdapters1(i) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e).context("EnumAdapters1"),
                };
                for j in 0..64 {
                    let output = match adapter.EnumOutputs(j) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e).context("EnumOutputs"),
                    };
                    let desc = output.GetDesc().context("DXGI output GetDesc")?;
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let mut monitor = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if !GetMonitorInfoW(desc.Monitor, &mut monitor).as_bool()
                        || monitor.dwFlags & 1 == 0
                    {
                        continue;
                    }
                    let name = String::from_utf16_lossy(
                        &desc.DeviceName[..desc
                            .DeviceName
                            .iter()
                            .position(|v| *v == 0)
                            .unwrap_or(desc.DeviceName.len())],
                    );
                    ensure!(
                        crate::vdd::real_source(&name).context("vdd::real_source")?,
                        "primary output is not a verified real monitor"
                    );
                    let a: IDXGIAdapter = adapter.cast().context("IDXGIAdapter cast")?;
                    let device = Device::with_adapter(Some(&a)).context("DDA adapter device")?;
                    let output: IDXGIOutput1 = output.cast().context("IDXGIOutput1 cast")?;
                    let duplication = output
                        .DuplicateOutput(&device.d3d)
                        .context("DuplicateOutput")?;
                    ensure!(
                        duplication.GetDesc().Rotation == DXGI_MODE_ROTATION_IDENTITY,
                        "rotated secure output is not supported"
                    );
                    let r = desc.DesktopCoordinates;
                    let rect = Rect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    };
                    ensure!(rect.valid(), "secure output rectangle");
                    return Ok(Self {
                        device,
                        output,
                        duplication,
                        rect,
                        converter: None,
                        size: (0, 0),
                        last_texture: None,
                        requested: (0, 0),
                        staging: None,
                        dirty: false,
                    });
                }
            }
            anyhow::bail!("no primary real output for Desktop Duplication")
        }
    }
    fn render(&mut self, texture: &ID3D11Texture2D, max_w: u32, max_h: u32) -> Result<Pixels> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let size = crate::secure_protocol::fit_size(desc.Width, desc.Height, max_w, max_h);
            if self.size != size || self.converter.is_none() {
                self.converter = Some(
                    Converter::new(
                        &self.device,
                        desc.Width,
                        desc.Height,
                        size.0,
                        size.1,
                        30,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    )
                    .context("DDA converter initialization")?,
                );
                self.size = size;
            }
            let scaled = self
                .converter
                .as_ref()
                .unwrap()
                .convert(texture)
                .context("DDA texture conversion")?;
            let bgra = self
                .device
                .bgra(&scaled, size.0, size.1, &mut self.staging)
                .context("DDA BGRA readback")?;
            let pixels = Pixels {
                width: size.0,
                height: size.1,
                rect: self.rect,
                bgra,
            };
            Ok(pixels)
        }
    }
    fn validate_output(&self) -> Result<()> {
        unsafe {
            let current = self
                .output
                .GetDesc()
                .context("validate DXGI output GetDesc")?;
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(current.Monitor, &mut monitor).as_bool()
                    && monitor.dwFlags & 1 != 0,
                "secure primary monitor changed"
            );
            let r = current.DesktopCoordinates;
            ensure!(
                self.rect
                    == Rect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom
                    },
                "secure output rectangle changed"
            );
            Ok(())
        }
    }
    /// Detect ACCESS_LOST throughout a Default frame's hold, without replacing it.
    fn probe(&mut self) -> Result<()> {
        self.validate_output()?;
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .duplication
                .AcquireNextFrame(0, &mut info, &mut resource)
            {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(()),
                Err(e) => Err(e).context("DDA probe AcquireNextFrame"),
                Ok(()) => {
                    // Preserve repaints seen during the hold, without replacing
                    // the held pixels or restarting their release timer.
                    let copied = (|| -> Result<()> {
                        if info.AccumulatedFrames > 0 || info.LastPresentTime != 0 {
                            let texture: ID3D11Texture2D =
                                resource.as_ref().context("DDA probe resource")?.cast()?;
                            self.last_texture = Some(
                                self.device
                                    .copy(&texture)
                                    .context("DDA probe texture copy")?,
                            );
                            self.dirty = true;
                        }
                        Ok(())
                    })();
                    drop(resource);
                    let released = self.duplication.ReleaseFrame();
                    copied?;
                    released.context("DDA probe ReleaseFrame")?;
                    Ok(())
                }
            }
        }
    }
    fn next(&mut self, max_w: u32, max_h: u32, force: bool) -> Result<Option<Pixels>> {
        let force = force || self.dirty || self.requested != (max_w, max_h);
        self.dirty = false;
        self.requested = (max_w, max_h);
        self.validate_output()?;
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .duplication
                .AcquireNextFrame(0, &mut info, &mut resource)
            {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return if force {
                        self.last_texture
                            .clone()
                            .map(|t| self.render(&t, max_w, max_h))
                            .transpose()
                    } else {
                        Ok(None)
                    };
                }
                Err(e) => return Err(e).context("AcquireNextFrame"),
                Ok(()) => {}
            }
            // Only copy while holding the DDA frame; render after ReleaseFrame.
            let copied = (|| -> Result<bool> {
                if info.AccumulatedFrames == 0 && info.LastPresentTime == 0 {
                    return Ok(false);
                }
                if info.AccumulatedFrames == 0 && !force {
                    return Ok(false);
                }
                let texture: ID3D11Texture2D = resource.context("DDA frame resource")?.cast()?;
                self.last_texture = Some(self.device.copy(&texture).context("DDA texture copy")?);
                Ok(true)
            })();
            let released = self.duplication.ReleaseFrame();
            let copied = copied?;
            released.context("ReleaseFrame")?;
            if (copied || force)
                && let Some(texture) = self.last_texture.clone()
            {
                return self.render(&texture, max_w, max_h).map(Some);
            }
            Ok(None)
        }
    }
}
#[derive(Default)]
pub struct Capture {
    duplication: Option<Duplication>,
    last_tick: Option<Instant>,
    pending: Option<(FrameGuard, Pixels)>,
}
impl Capture {
    pub fn validate_default(&mut self) -> Result<()> {
        self.duplication
            .as_mut()
            .context("Default duplication")?
            .probe()
    }
    /// A continuity gap discards pixels, but keeps costly DDA initialization
    /// while a verified LockApp settles again. Switches/errors still reset all.
    pub fn suspend(&mut self, settling: bool) {
        if settling {
            self.pending = None;
            self.last_tick = None;
        } else {
            self.reset();
        }
    }
    pub fn reset(&mut self) {
        self.duplication = None;
        self.last_tick = None;
        self.pending = None;
    }
    pub fn next(
        &mut self,
        w: u32,
        h: u32,
        force: bool,
        default: bool,
        generation: u64,
    ) -> Result<Option<Pixels>> {
        let result = if default {
            self.next_default(w, h, force, generation)
        } else {
            self.next_winlogon(w, h, force)
        };
        if result.is_err() {
            self.reset(); // Never retry across ACCESS_LOST with a held Default frame.
        }
        result
    }
    fn next_default(
        &mut self,
        w: u32,
        h: u32,
        force: bool,
        generation: u64,
    ) -> Result<Option<Pixels>> {
        if let Some((guard, _)) = &self.pending {
            self.duplication
                .as_mut()
                .context("held frame duplication")?
                .probe()?;
            match guard.check(Instant::now(), generation, true) {
                FrameRelease::Wait => return Ok(None),
                FrameRelease::Discard => {
                    self.reset();
                    anyhow::bail!("Default frame continuity lost");
                }
                FrameRelease::Send => return Ok(self.pending.take().map(|(_, pixels)| pixels)),
            }
        }
        // Force/resize cannot bypass the four-fps Default cap.
        if self
            .last_tick
            .is_some_and(|t| t.elapsed() < secure_policy::DEFAULT_FRAME_INTERVAL)
        {
            return Ok(None);
        }
        if self.duplication.is_none() {
            self.duplication = Some(Duplication::new()?);
            // Cold DDA initialization can exceed CONTINUITY. Re-observe on
            // return, then capture on a later tick after continuity settles.
            return Ok(None);
        }
        if let Some(pixels) = self.duplication.as_mut().unwrap().next(w, h, force)? {
            let now = Instant::now();
            self.last_tick = Some(now);
            self.pending = Some((FrameGuard::new(now, generation), pixels));
        }
        Ok(None)
    }
    fn next_winlogon(&mut self, w: u32, h: u32, force: bool) -> Result<Option<Pixels>> {
        if !force
            && self
                .last_tick
                .is_some_and(|t| t.elapsed() < Duration::from_secs_f64(1. / 30.))
        {
            return Ok(None);
        }
        if self.duplication.is_none() {
            self.duplication = Some(Duplication::new()?);
        }
        let mut result = self.duplication.as_mut().unwrap().next(w, h, force);
        if result.as_ref().err().is_some_and(|e| {
            e.downcast_ref::<windows::core::Error>().is_some_and(|e| {
                matches!(e.code(), DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_INVALID_CALL)
            })
        }) {
            self.duplication = None;
            self.duplication = Some(Duplication::new()?);
            result = self.duplication.as_mut().unwrap().next(w, h, true);
        }
        if matches!(result, Ok(Some(_))) {
            self.last_tick = Some(Instant::now());
        }
        result
    }
}

/// The exact Windows LockApp identity, visible and uncloaked, covering every
/// active monitor. These checks reduce risk; they are not a DWM isolation boundary.
fn lock_app_covers_screen(session: u32) -> bool {
    use windows::{
        Win32::{
            Foundation::{ERROR_SUCCESS, GetLastError, LPARAM, RECT, SetLastError},
            Globalization::{CSTR_EQUAL, CompareStringOrdinal},
            Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Storage::Packaging::Appx::GetPackageFamilyName,
            System::{
                RemoteDesktop::ProcessIdToSessionId, SystemInformation::GetSystemWindowsDirectoryW,
                Threading::*,
            },
            UI::WindowsAndMessaging::*,
        },
        core::PWSTR,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut cloaked = 1u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
        .is_err()
            || cloaked != 0
        {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut actual_session = 0;
        if pid == 0
            || ProcessIdToSessionId(pid, &mut actual_session).is_err()
            || actual_session != session
        {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let process = crate::secure::Handle(process);
        let mut path = [0u16; 32768];
        let mut len = path.len() as u32;
        if QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
        .is_err()
        {
            return false;
        }
        let mut directory = [0u16; 32768];
        let n = GetSystemWindowsDirectoryW(Some(&mut directory)) as usize;
        if n == 0 || n >= directory.len() {
            return false;
        }
        let expected: Vec<u16> = directory[..n]
            .iter()
            .copied()
            .chain(r"\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe".encode_utf16())
            .collect();
        if CompareStringOrdinal(&path[..len as usize], &expected, true) != CSTR_EQUAL {
            return false;
        }
        let mut family = [0u16; 256];
        let mut n = family.len() as u32;
        if GetPackageFamilyName(process.0, &mut n, Some(PWSTR(family.as_mut_ptr())))
            != ERROR_SUCCESS
            || n == 0
            || n as usize > family.len()
            || family[n as usize - 1] != 0
            || family[..n as usize - 1]
                != "Microsoft.LockApp_cw5n1h2txyewy"
                    .encode_utf16()
                    .collect::<Vec<_>>()
        {
            return false;
        }
        let mut window = RECT::default();
        if GetWindowRect(hwnd, &mut window).is_err() {
            return false;
        }
        struct Coverage {
            window: RECT,
            monitors: Vec<Rect>,
            covered: bool,
        }
        fn rect(r: RECT) -> Rect {
            Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }
        }
        unsafe extern "system" fn monitor(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            data: LPARAM,
        ) -> windows::core::BOOL {
            unsafe {
                let coverage = &mut *(data.0 as *mut Coverage);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                    coverage.covered = false;
                } else {
                    let (w, m) = (coverage.window, info.rcMonitor);
                    coverage.monitors.push(rect(m));
                    coverage.covered &= w.left <= m.left
                        && w.top <= m.top
                        && w.right >= m.right
                        && w.bottom >= m.bottom;
                }
                windows::core::BOOL(1)
            }
        }
        let mut coverage = Coverage {
            window,
            monitors: Vec::new(),
            covered: true,
        };
        if !EnumDisplayMonitors(
            None,
            None,
            Some(monitor),
            LPARAM((&mut coverage as *mut Coverage) as isize),
        )
        .as_bool()
            || coverage.monitors.is_empty()
            || !coverage.covered
        {
            return false;
        }
        // Foreground does not imply topmost: higher Z-band accessibility/UI
        // windows can cover LockApp without taking focus. Bound even cyclic or
        // changing walks, and refuse on inspection errors.
        let mut above = hwnd;
        for count in 0..=256 {
            SetLastError(ERROR_SUCCESS);
            above = match GetWindow(above, GW_HWNDPREV) {
                Ok(next) => next,
                Err(_) if GetLastError() == ERROR_SUCCESS => {
                    return GetForegroundWindow() == hwnd;
                }
                Err(_) => return false,
            };
            if count == 256 {
                return false;
            }
            if !IsWindowVisible(above).as_bool() {
                continue;
            }
            let mut owner = 0;
            GetWindowThreadProcessId(above, Some(&mut owner));
            if owner == 0 {
                return false;
            }
            if owner == pid {
                continue;
            }
            let mut cloaked = 1u32;
            if DwmGetWindowAttribute(
                above,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            )
            .is_err()
            {
                return false;
            }
            if cloaked != 0 {
                continue;
            }
            let mut overlay = RECT::default();
            if GetWindowRect(above, &mut overlay).is_err()
                || coverage
                    .monitors
                    .iter()
                    .any(|m| rect(overlay).intersects(*m))
            {
                return false;
            }
        }
        false
    }
}
/// Live rectangle of the primary output selected by the duplication path.
pub fn primary_rect() -> Result<Rect> {
    unsafe {
        let monitor = MonitorFromPoint(Default::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            GetMonitorInfoW(monitor, &mut info).as_bool(),
            "live secure output"
        );
        let r = info.rcMonitor;
        let rect = Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
        ensure!(rect.valid(), "live secure rectangle");
        Ok(rect)
    }
}
