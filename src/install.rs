//! End-user setup, also the single implementation a future MSI custom action calls.
/// Host-only purge retains the viewer identity and migration tombstone.
pub fn purge_host_data(directory: &std::path::Path) -> anyhow::Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name() == "viewer" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SasPolicyState {
    version: u32,
    previous: Option<u32>,
}
/// Create a record only for a policy change, before touching policy, and retain
/// the original record across upgrades.
/// No record on uninstall means this installation never owned the policy.
pub fn sas_policy_transition(
    current: Option<u32>,
    saved: Option<SasPolicyState>,
    uninstall: bool,
) -> anyhow::Result<(Option<u32>, Option<SasPolicyState>)> {
    anyhow::ensure!(
        saved.is_none_or(|s| s.version == 1),
        "unknown SAS policy state version"
    );
    if uninstall {
        return Ok((saved.map_or(current, |s| s.previous), None));
    }
    let enabled = match current {
        None | Some(0) => 1,
        Some(1) => 1,
        Some(2 | 3) => 3,
        Some(_) => anyhow::bail!("SoftwareSASGeneration must be a DWORD from 0 to 3"),
    };
    Ok((
        Some(enabled),
        saved.or_else(|| {
            (Some(enabled) != current).then_some(SasPolicyState {
                version: 1,
                previous: current,
            })
        }),
    ))
}
#[cfg(any(windows, test))]
fn aside_name(
    path: &std::path::Path,
    pid: u32,
    mut exists: impl FnMut(&std::path::Path) -> bool,
) -> std::path::PathBuf {
    for counter in 0u64.. {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!("-{pid}-{counter}.old"));
        let candidate = path.with_file_name(name);
        if !exists(&candidate) {
            return candidate;
        }
    }
    unreachable!("exhausted aside names")
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    RequireElevation,
    StopHost,
    StopService,
    ValidateViewerRuntime,
    CopyFiles,
    InstallDriver,
    DisableDisplay,
    ConfigureService,
    ConfigureSas,
    Firewall,
    Logon,
    StartService,
    RemoveDevice,
    RemoveDriver,
    RemoveService,
    RemoveFirewall,
    RemoveLogon,
    RestoreSas,
    RemoveFiles,
    PurgeIdentity,
}
pub fn plan(uninstall: bool, purge: bool) -> Vec<Step> {
    use Step::*;
    if uninstall {
        let mut steps = vec![
            RequireElevation,
            StopService,
            StopHost,
            DisableDisplay,
            RemoveDevice,
            RemoveDriver,
            RemoveService,
            RemoveFirewall,
            RemoveLogon,
            RestoreSas,
            RemoveFiles,
        ];
        if purge {
            steps.push(PurgeIdentity);
        }
        steps
    } else {
        vec![
            RequireElevation,
            ValidateViewerRuntime,
            StopService,
            StopHost,
            CopyFiles,
            InstallDriver,
            DisableDisplay,
            ConfigureService,
            ConfigureSas,
            Firewall,
            Logon,
            StartService,
        ]
    }
}
/// The saved package name is data, never an arbitrary uninstall path.
pub fn valid_package_name(name: &str) -> bool {
    name.strip_prefix("oem")
        .and_then(|s| s.strip_suffix(".inf"))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}
/// Validate declarations, not comments or arbitrary substrings. Windows stores
/// this package's INF as UTF-16LE; also accept the ANSI/UTF-8 ASCII declarations.
pub fn is_mtt_inf(bytes: &[u8]) -> bool {
    let text = if bytes.starts_with(&[0xff, 0xfe]) {
        if bytes.len() % 2 != 0 {
            return false;
        }
        let words: Vec<_> = bytes[2..]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        let Ok(text) = String::from_utf16(&words) else {
            return false;
        };
        text
    } else {
        let Ok(text) = std::str::from_utf8(bytes) else {
            return false;
        };
        text.to_owned()
    };
    let (mut catalog, mut hardware) = (false, false);
    let mut section = String::new();
    for line in text.lines() {
        let line = line
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if line.starts_with('[') && line.ends_with(']') {
            section = line;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if section == "[version]" && key.trim() == "catalogfile" {
            // Conflicting declarations must never validate an unrelated package.
            if value.trim().trim_matches('"') != "mttvdd.cat" {
                return false;
            }
            catalog = true;
        }
        if section == "[standard.ntamd64]" && key.trim().starts_with('%') {
            hardware |= value
                .split(',')
                .nth(1)
                .is_some_and(|id| id.trim().trim_matches('"') == r"root\mttvdd");
        }
    }
    catalog && hardware
}
#[cfg(windows)]
mod platform {
    use super::*;
    use crate::vdd::{self, wide};
    use anyhow::{Context, Result, ensure};
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Devices::DeviceAndDriverInstallation::*,
            Foundation::*,
            Security::*,
            Storage::FileSystem::*,
            System::{Services::*, Threading::*},
        },
        core::{PCWSTR, w},
    };
    const RUN_KEY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run");
    const REG_NAME: PCWSTR = w!("SillWindows");
    const SAS_KEY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
    const SAS_VALUE: PCWSTR = w!("SoftwareSASGeneration");
    pub fn software_sas_policy() -> Result<Option<u32>> {
        use windows::Win32::System::Registry::*;
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        let result = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                SAS_KEY,
                SAS_VALUE,
                RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut size),
            )
        };
        if result == ERROR_FILE_NOT_FOUND || result == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        result
            .ok()
            .context("read SoftwareSASGeneration DWORD policy")?;
        ensure!(size == 4, "invalid SoftwareSASGeneration DWORD size");
        Ok(Some(value))
    }
    fn write_sas_policy(value: Option<u32>) -> Result<()> {
        use windows::Win32::System::Registry::*;
        unsafe {
            let mut key = HKEY::default();
            let result = if value.is_some() {
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    SAS_KEY,
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE | KEY_WOW64_64KEY,
                    None,
                    &mut key,
                    None,
                )
            } else {
                RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    SAS_KEY,
                    None,
                    KEY_SET_VALUE | KEY_WOW64_64KEY,
                    &mut key,
                )
            };
            if value.is_none() && (result == ERROR_FILE_NOT_FOUND || result == ERROR_PATH_NOT_FOUND)
            {
                return Ok(());
            }
            result.ok()?;
            let result = if let Some(value) = value {
                RegSetValueExW(key, SAS_VALUE, None, REG_DWORD, Some(&value.to_le_bytes()))
            } else {
                RegDeleteValueW(key, SAS_VALUE)
            };
            let _ = RegCloseKey(key);
            if !(value.is_none() && result == ERROR_FILE_NOT_FOUND) {
                result.ok()?;
            }
        }
        Ok(())
    }
    fn configure_sas(uninstall: bool) -> Result<()> {
        let path = root()?.join("sas-policy.json");
        let saved = match fs::symlink_metadata(&path) {
            Ok(_) => {
                vdd::secure_file(&path)?;
                Some(serde_json::from_slice::<SasPolicyState>(&fs::read(&path)?)?)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if uninstall && saved.is_none() {
            return Ok(());
        }
        // Uninstall restores the saved value even if policy was changed or its
        // type is now invalid. It does not need to read the current DWORD.
        let current = if uninstall {
            None
        } else {
            software_sas_policy()?
        };
        let (wanted, record) = sas_policy_transition(current, saved, uninstall)?;
        if saved.is_none()
            && let Some(record) = record
        {
            use std::io::Write;
            let temp = path.with_file_name("sas-policy.json.new");
            if temp.exists() {
                fs::remove_file(&temp)?;
            }
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)?;
            file.write_all(&serde_json::to_vec(&record)?)?;
            file.sync_all()?;
            drop(file);
            vdd::secure_file(&temp)?;
            unsafe {
                // Publish only a complete, protected record. Never replace an
                // existing backup, including one published by another repair.
                MoveFileExW(
                    PCWSTR(wide(&temp).as_ptr()),
                    PCWSTR(wide(&path).as_ptr()),
                    MOVEFILE_WRITE_THROUGH,
                )?;
            }
        }
        if uninstall || wanted != current {
            write_sas_policy(wanted)?;
        }
        // Keep the record on a write failure, so a repair/uninstall can retry.
        if uninstall {
            fs::remove_file(&path)?;
        }
        Ok(())
    }
    const DRIVER_FILES: &[(&str, &[u8])] = &[
        (
            "MttVDD.inf",
            include_bytes!("../third_party/virtual-display-driver/MttVDD.inf"),
        ),
        (
            "MttVDD.dll",
            include_bytes!("../third_party/virtual-display-driver/MttVDD.dll"),
        ),
        (
            "mttvdd.cat",
            include_bytes!("../third_party/virtual-display-driver/mttvdd.cat"),
        ),
        (
            "LICENSE",
            include_bytes!("../third_party/virtual-display-driver/LICENSE"),
        ),
        (
            "SOURCE.md",
            include_bytes!("../third_party/virtual-display-driver/SOURCE.md"),
        ),
    ];
    pub fn root() -> Result<PathBuf> {
        Ok(
            PathBuf::from(std::env::var_os("ProgramFiles").context("ProgramFiles unavailable")?)
                .join("SillWindows"),
        )
    }
    pub fn elevated() -> Result<()> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
            let mut info = TOKEN_ELEVATION::default();
            let mut size = 0;
            let result = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut info as *mut _ as *mut _),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut size,
            );
            let _ = CloseHandle(token);
            result?;
            ensure!(
                info.TokenIsElevated != 0,
                "Administrator rights required. Open PowerShell with Run as administrator, then run sill-windows install or uninstall again."
            );
        }
        Ok(())
    }
    struct Sc(SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
    fn manager() -> Result<Sc> {
        Ok(Sc(unsafe {
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)?
        }))
    }
    fn existing(manager: &Sc) -> Result<Option<Sc>> {
        match unsafe { OpenServiceW(manager.0, w!("SillWindowsService"), SERVICE_ALL_ACCESS) } {
            Ok(s) => Ok(Some(Sc(s))),
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn stop_service(manager: &Sc) -> Result<()> {
        if let Some(service) = existing(manager)? {
            unsafe {
                let mut status = SERVICE_STATUS::default();
                QueryServiceStatus(service.0, &mut status)?;
                if status.dwCurrentState == SERVICE_STOPPED {
                    return Ok(());
                }
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    QueryServiceStatus(service.0, &mut status)?;
                    if status.dwCurrentState == SERVICE_STOPPED {
                        break;
                    }
                    if status.dwCurrentState != SERVICE_START_PENDING
                        && status.dwCurrentState != SERVICE_STOP_PENDING
                        && let Err(e) = ControlService(service.0, SERVICE_CONTROL_STOP, &mut status)
                        && e.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult()
                        && e.code() != ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult()
                    {
                        return Err(e.into());
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "Sill service did not stop within 30 seconds"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Ok(())
    }
    fn configure_service(manager: &Sc, exe: &Path) -> Result<()> {
        let path = wide(format!("\"{}\" service", exe.display()));
        unsafe {
            if let Some(service) = existing(manager)? {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(path.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    w!("LocalSystem"),
                    PCWSTR::null(),
                    w!("Sill Windows Service"),
                )?;
            } else {
                let _service = Sc(CreateServiceW(
                    manager.0,
                    w!("SillWindowsService"),
                    w!("Sill Windows Service"),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(path.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )?);
            }
        }
        Ok(())
    }
    fn install_driver(inf: &Path) -> Result<()> {
        let inf = wide(inf);
        let mut published = [0u16; 32768];
        unsafe {
            SetupCopyOEMInfW(
                PCWSTR(inf.as_ptr()),
                PCWSTR::null(),
                SPOST_PATH,
                SP_COPY_STYLE(0),
                Some(&mut published),
                None,
                None,
            )?;
            let published = vdd::string(&published);
            let package = Path::new(&published)
                .file_name()
                .and_then(|s| s.to_str())
                .context("driver store INF name missing")?;
            ensure!(
                valid_package_name(package),
                "unexpected driver-store INF name"
            );
            let state = root()?.join("driver-package.txt");
            if state.exists() {
                fs::remove_file(&state)?;
            }
            use std::io::Write;
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&state)?
                .write_all(package.as_bytes())?;
            vdd::secure_file(&state)?;
            let (_, found) = vdd::devices()?;
            ensure!(
                found.len() <= 1,
                "Multiple Root\\MttVDD devices exist; remove duplicates before installing Sill"
            );
            let mut created = None;
            if found.is_empty() {
                let set = vdd::DeviceSet(SetupDiCreateDeviceInfoList(
                    Some(&vdd::DISPLAY_CLASS),
                    None,
                )?);
                let mut data = SP_DEVINFO_DATA {
                    cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                SetupDiCreateDeviceInfoW(
                    set.0,
                    w!("Display"),
                    &vdd::DISPLAY_CLASS,
                    w!("Sill Virtual Display (MttVDD)"),
                    None,
                    DICD_GENERATE_ID,
                    Some(&mut data),
                )?;
                let ids: Vec<u8> = wide(vdd::HARDWARE_ID)
                    .into_iter()
                    .chain(Some(0))
                    .flat_map(|c| c.to_le_bytes())
                    .collect();
                SetupDiSetDeviceRegistryPropertyW(set.0, &mut data, SPDRP_HARDWAREID, Some(&ids))?;
                SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, Some(&data))?;
                created = Some((set, data));
            }
            let mut reboot = windows::core::BOOL(0);
            if let Err(e) = UpdateDriverForPlugAndPlayDevicesW(
                None,
                w!("Root\\MttVDD"),
                PCWSTR(inf.as_ptr()),
                INSTALLFLAG_FORCE | INSTALLFLAG_NONINTERACTIVE,
                Some(&mut reboot),
            ) {
                if let Some((set, data)) = created {
                    let _ = SetupDiCallClassInstaller(DIF_REMOVE, set.0, Some(&data));
                }
                return Err(e.into());
            }
            vdd::set_enabled(false)?;
            if reboot.as_bool() {
                println!(
                    "Windows reports that a restart is required to finish the driver installation."
                );
            }
        }
        Ok(())
    }
    fn device_package(set: &vdd::DeviceSet, data: &SP_DEVINFO_DATA) -> Result<Option<String>> {
        use windows::Win32::Devices::Properties::*;
        let mut bytes = [0u8; 1024];
        let mut kind = DEVPROPTYPE::default();
        let mut size = 0;
        unsafe {
            match SetupDiGetDevicePropertyW(
                set.0,
                data,
                &DEVPKEY_Device_DriverInfPath,
                &mut kind,
                Some(&mut bytes),
                Some(&mut size),
                0,
            ) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
                Err(e) => return Err(e).context("read device driver INF"),
            }
        }
        ensure!(
            kind == DEVPROP_TYPE_STRING && size as usize <= bytes.len() && size % 2 == 0,
            "invalid driver INF property"
        );
        let words: Vec<_> = bytes[..size as usize]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        let name = vdd::string(&words);
        ensure!(
            valid_package_name(&name),
            "unexpected device driver INF name"
        );
        Ok(Some(name))
    }
    fn remove_driver(packages: &[String]) -> Result<()> {
        let state = root()?.join("driver-package.txt");
        if state.exists() {
            vdd::secure_file(&state)?;
        }
        let recorded = fs::read_to_string(&state).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(String::new())
            } else {
                Err(e)
            }
        })?;
        let names: Vec<_> = if packages.is_empty() {
            recorded.lines().map(str::to_owned).collect()
        } else {
            packages.to_vec()
        };
        for name in names {
            ensure!(valid_package_name(&name), "invalid stored driver INF name");
            let path =
                PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot unavailable")?)
                    .join("INF")
                    .join(name);
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("read published INF"),
            };
            ensure!(
                is_mtt_inf(&bytes),
                "refusing to uninstall an INF without Root\\MttVDD and CatalogFile=MttVDD.cat: {}",
                path.display()
            );
            unsafe {
                let mut reboot = windows::core::BOOL(0);
                match DiUninstallDriverW(
                    None,
                    PCWSTR(wide(&path).as_ptr()),
                    DIUNINSTALLDRIVER_FLAGS(0),
                    Some(&mut reboot),
                ) {
                    Ok(()) => {}
                    Err(e)
                        if e.code() == ERROR_NOT_FOUND.to_hresult()
                            || e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {}
                    Err(e) => return Err(e).context("remove MttVDD driver package"),
                }
                if reboot.as_bool() {
                    println!("Restart Windows to finish removing the driver.");
                }
            }
        }
        if state.exists() {
            fs::remove_file(state)?;
        }
        Ok(())
    }
    fn firewall_policy(exe: Option<&Path>) -> Result<()> {
        use windows::{
            Win32::{NetworkManagement::WindowsFirewall::*, System::Com::*},
            core::BSTR,
        };
        unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED);
            initialized.ok()?;
            struct Com;
            impl Drop for Com {
                fn drop(&mut self) {
                    unsafe {
                        CoUninitialize();
                    }
                }
            }
            let _com = Com;
            let policy: INetFwPolicy2 =
                CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            let rules = policy.Rules()?;
            let name = BSTR::from("SillWindows");
            // GPO rules can remain visible after Remove returns S_OK. Require
            // progress and cap work even if another process keeps adding rules.
            let mut remaining = 64;
            loop {
                match rules.Item(&name) {
                    Ok(_) => {}
                    Err(e)
                        if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                            || e.code() == ERROR_NOT_FOUND.to_hresult() =>
                    {
                        break;
                    }
                    Err(e) => return Err(e).context("find Sill firewall rule"),
                }
                if remaining == 0 {
                    eprintln!(
                        "Warning: SillWindows firewall rule remains after 64 removal attempts; continuing."
                    );
                    break;
                }
                let before = rules.Count()?;
                if let Err(e) = rules.Remove(&name) {
                    eprintln!(
                        "Warning: cannot remove SillWindows firewall rule (possibly managed by Group Policy): {e}; continuing."
                    );
                    break;
                }
                remaining -= 1;
                if rules.Count()? >= before {
                    if rules.Item(&name).is_ok() {
                        eprintln!(
                            "Warning: non-removable SillWindows firewall rule remains (possibly managed by Group Policy); continuing."
                        );
                    }
                    break;
                }
            }
            if let Some(exe) = exe {
                let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
                rule.SetName(&BSTR::from("SillWindows"))?;
                rule.SetDescription(&BSTR::from("Sill Windows Android streaming host"))?;
                rule.SetApplicationName(&BSTR::from(
                    exe.to_str().context("non-Unicode install path")?,
                ))?;
                rule.SetProtocol(6)?;
                rule.SetLocalPorts(&BSTR::from("7455"))?;
                rule.SetDirection(NET_FW_RULE_DIR_IN)?;
                rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
                rule.SetAction(NET_FW_ACTION_ALLOW)?;
                rule.SetEnabled(VARIANT_BOOL(-1))?;
                rules.Add(&rule)?;
            }
        }
        Ok(())
    }
    fn remove_rule() -> Result<()> {
        firewall_policy(None)
    }
    fn firewall(exe: &Path) -> Result<()> {
        firewall_policy(Some(exe))
    }
    /// Installer-only marker under Program Files (ordinary users cannot create it).
    /// Hosts running from a checkout do not watch it, preserving development hosts.
    pub fn stop_requested() -> bool {
        match (std::env::current_exe(), root()) {
            (Ok(exe), Ok(root)) => {
                exe.parent().is_some_and(|p| same_path(p, &root))
                    && root.join("stop.request").exists()
            }
            _ => false,
        }
    }
    fn same_path(a: &Path, b: &Path) -> bool {
        use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
        let a = fs::canonicalize(a).unwrap_or_else(|_| a.to_owned());
        let b = fs::canonicalize(b).unwrap_or_else(|_| b.to_owned());
        unsafe { CompareStringOrdinal(&wide(&a), &wide(&b), true) == CSTR_EQUAL }
    }
    struct StopMarker(PathBuf);
    impl Drop for StopMarker {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    fn service_pid(manager: &Sc) -> Result<u32> {
        let Some(service) = existing(manager)? else {
            return Ok(0);
        };
        let mut bytes = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
        let mut needed = 0;
        unsafe {
            QueryServiceStatusEx(
                service.0,
                SC_STATUS_PROCESS_INFO,
                Some(&mut bytes),
                &mut needed,
            )?;
            Ok(
                std::ptr::read_unaligned(bytes.as_ptr().cast::<SERVICE_STATUS_PROCESS>())
                    .dwProcessId,
            )
        }
    }
    fn stop_host(root: &Path, manager: &Sc) -> Result<()> {
        use windows::Win32::System::Diagnostics::ToolHelp::*;
        if !root.exists() {
            return Ok(());
        }
        vdd::secure_directory(root)?;
        let marker = root.join("stop.request");
        if marker.exists() {
            fs::remove_file(&marker)?;
        }
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(marker)?;
        let target = root.join("sill-windows.exe");
        let service_pid = service_pid(manager)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut running = false;
            unsafe {
                let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
                let mut entry = PROCESSENTRY32W {
                    dwSize: size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                let mut found = Process32FirstW(snapshot, &mut entry).is_ok();
                while found {
                    if entry.th32ProcessID != std::process::id()
                        && entry.th32ProcessID != service_pid
                        && let Ok(process) = OpenProcess(
                            PROCESS_QUERY_LIMITED_INFORMATION,
                            false,
                            entry.th32ProcessID,
                        )
                    {
                        let mut name = [0u16; 32768];
                        let mut len = name.len() as u32;
                        let result = QueryFullProcessImageNameW(
                            process,
                            PROCESS_NAME_WIN32,
                            windows::core::PWSTR(name.as_mut_ptr()),
                            &mut len,
                        );
                        let _ = CloseHandle(process);
                        if result.is_ok()
                            && same_path(Path::new(&vdd::string(&name[..len as usize])), &target)
                        {
                            running = true;
                        }
                    }
                    found = Process32NextW(snapshot, &mut entry).is_ok();
                }
                let _ = CloseHandle(snapshot);
            }
            if !running {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "Sill is still open after 30 seconds. Close Connect, all stream windows and the Sill host, then rerun setup."
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn remove_files(root: &Path) -> Result<()> {
        if !root.exists() {
            return Ok(());
        }
        let paths = fs::read_dir(root)?
            .map(|item| item.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        for path in paths {
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else if let Err(e) = fs::remove_file(&path) {
                // The uninstaller itself may be the installed executable.
                // Move it aside first (a running image can be renamed), so the
                // boot-time delete cannot remove a reinstall's sill-windows.exe.
                ensure!(
                    matches!(e.raw_os_error(), Some(5 | 32)),
                    "{}: {e}",
                    path.display()
                );
                let aside = aside_name(&path, std::process::id(), |p| p.exists());
                let doomed = match fs::rename(&path, &aside) {
                    Ok(()) => aside,
                    Err(e) => {
                        eprintln!(
                            "WARNING: could not move {} aside: {e}. Windows must restart before reinstalling Sill; otherwise the new file may be deleted at reboot.",
                            path.display()
                        );
                        path.clone()
                    }
                };
                unsafe {
                    MoveFileExW(
                        PCWSTR(wide(&doomed).as_ptr()),
                        PCWSTR::null(),
                        MOVEFILE_DELAY_UNTIL_REBOOT,
                    )?;
                }
                println!("Restart Windows to delete {}", doomed.display());
            }
        }
        if fs::remove_dir(root).is_err() {
            unsafe {
                MoveFileExW(
                    PCWSTR(wide(root).as_ptr()),
                    PCWSTR::null(),
                    MOVEFILE_DELAY_UNTIL_REBOOT,
                )?;
            }
            println!("Restart Windows to delete {}", root.display());
        }
        Ok(())
    }
    pub fn execute(uninstall: bool, purge: bool) -> Result<()> {
        elevated()?; // before creating a file or opening the SCM for writes
        let root = root()?;
        let exe = root.join("sill-windows.exe");
        let inf = vdd::inf_path(&root);
        let manager = manager()?;
        let _marker = StopMarker(root.join("stop.request"));
        let mut packages = Vec::new();
        for step in plan(uninstall, purge) {
            println!("{step:?}");
            let result: Result<()> = (|| {
                use Step::*;
                match step {
                    RequireElevation => {}
                    ValidateViewerRuntime => sill_viewer::runtime::validate(
                        std::env::current_exe()?
                            .parent()
                            .context("build output directory missing")?,
                    )?,
                    StopHost => stop_host(&root, &manager)?,
                    StopService => stop_service(&manager)?,
                    CopyFiles => {
                        vdd::secure_directory(&root)?;
                        vdd::secure_directory(&root.join("driver"))?;
                        // Set the protected VDDPATH before the first driver bind.
                        vdd::write_config(crate::vdd::envelope(None, (1920, 1080), 60))?;
                        let source = std::env::current_exe()?
                            .parent()
                            .context("build output directory missing")?
                            .to_path_buf();
                        sill_viewer::runtime::validate(&source)?;
                        let mut files = sill_viewer::runtime::FILES.to_vec();
                        files.push("sill-windows.exe");
                        sill_viewer::runtime::install_payload(
                            &source,
                            &root,
                            &files,
                            vdd::secure_file,
                        )?;
                        for (name, bytes) in [
                            ("LICENSE", include_bytes!("../LICENSE").as_slice()),
                            ("NOTICE", include_bytes!("../NOTICE").as_slice()),
                        ] {
                            let path = root.join(name);
                            if path.exists() {
                                fs::remove_file(&path)?;
                            }
                            use std::io::Write;
                            fs::OpenOptions::new()
                                .create_new(true)
                                .write(true)
                                .open(&path)?
                                .write_all(bytes)?;
                            vdd::secure_file(&path)?;
                        }
                        for (name, bytes) in DRIVER_FILES {
                            use std::io::Write;
                            let path = root.join("driver").join(name);
                            if path.exists() {
                                fs::remove_file(&path)?;
                            }
                            let mut file = fs::OpenOptions::new()
                                .create_new(true)
                                .write(true)
                                .open(&path)?;
                            file.write_all(bytes)?;
                            drop(file);
                            vdd::secure_file(&path)?;
                        }
                    }
                    InstallDriver => install_driver(&inf)?,
                    DisableDisplay => vdd::set_enabled(false)?,
                    ConfigureService => configure_service(&manager, &exe)?,
                    ConfigureSas => configure_sas(false)?,
                    Firewall => firewall(&exe)?,
                    Logon => vdd::registry_string(
                        RUN_KEY,
                        REG_NAME,
                        Some(&format!("\"{}\" run", exe.display())),
                    )?,
                    StartService => {
                        let _ = fs::remove_file(root.join("stop.request"));
                        let service = existing(&manager)?.context("service was not created")?;
                        unsafe {
                            StartServiceW(service.0, None)?;
                        }
                        let deadline = Instant::now() + Duration::from_secs(25);
                        loop {
                            let mut status = SERVICE_STATUS::default();
                            unsafe {
                                QueryServiceStatus(service.0, &mut status)?;
                            }
                            if status.dwCurrentState == SERVICE_RUNNING {
                                break;
                            }
                            ensure!(
                                status.dwCurrentState != SERVICE_STOPPED
                                    && Instant::now() < deadline,
                                "Sill service failed to start; check Windows Event Viewer"
                            );
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                    RemoveDevice => {
                        let (set, devices) = vdd::devices_with_presence(false)?;
                        for data in &devices {
                            if let Some(package) = device_package(&set, data)?
                                && !packages.contains(&package)
                            {
                                packages.push(package);
                            }
                        }
                        // Persist before removing nodes so interrupted uninstall can retry.
                        if !packages.is_empty() {
                            vdd::secure_directory(&root)?;
                            let state = root.join("driver-package.txt");
                            if state.exists() {
                                vdd::secure_file(&state)?;
                            }
                            fs::write(&state, packages.join("\n"))?;
                            vdd::secure_file(&state)?;
                        }
                        for data in devices {
                            unsafe {
                                SetupDiCallClassInstaller(DIF_REMOVE, set.0, Some(&data))?;
                            }
                        }
                    }
                    RemoveDriver => remove_driver(&packages)?,
                    RemoveService => {
                        if let Some(service) = existing(&manager)? {
                            unsafe {
                                DeleteService(service.0)?;
                            }
                        }
                    }
                    RemoveFirewall => remove_rule()?,
                    RemoveLogon => vdd::registry_string(RUN_KEY, REG_NAME, None)?,
                    RestoreSas => configure_sas(true)?,
                    RemoveFiles => {
                        vdd::registry_string(
                            w!("SOFTWARE\\MikeTheTech\\VirtualDisplayDriver"),
                            w!("VDDPATH"),
                            None,
                        )?;
                        vdd::remove_empty_driver_key()?;
                        remove_files(&root)?;
                    }
                    PurgeIdentity => {
                        let dir = crate::identity::default_directory()?;
                        super::purge_host_data(&dir)?;
                    }
                }
                Ok(())
            })();
            result.with_context(|| {
                format!(
                    "{step:?} failed; correct the error and rerun {}",
                    if uninstall { "uninstall" } else { "install" }
                )
            })?;
        }
        println!(
            "Sill Windows {} complete.{}",
            if uninstall { "uninstall" } else { "install" },
            if uninstall {
                ""
            } else {
                " Start the host from the installed path, or sign out and back in."
            }
        );
        Ok(())
    }
}
#[cfg(windows)]
pub use platform::*;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sas_policy_install_repair_and_exact_uninstall_restore() {
        for (previous, installed) in [(None, 1), (Some(0), 1), (Some(2), 3)] {
            let (current, state) = sas_policy_transition(previous, None, false).unwrap();
            assert_eq!(current, Some(installed));
            assert_eq!(state.unwrap().previous, previous);
            let encoded = serde_json::to_vec(&state.unwrap()).unwrap();
            assert_eq!(
                serde_json::from_slice::<SasPolicyState>(&encoded).unwrap(),
                state.unwrap()
            );
            assert_eq!(
                sas_policy_transition(current, state, false).unwrap(),
                (current, state)
            );
            // Repair after another writer disables policy retains the original backup.
            assert_eq!(
                sas_policy_transition(Some(0), state, false).unwrap(),
                (Some(1), state)
            );
            let (restored, removed) = sas_policy_transition(Some(3), state, true).unwrap();
            assert_eq!((restored, removed), (previous, None));
            assert_eq!(
                sas_policy_transition(restored, removed, true).unwrap(),
                (previous, None)
            );
        }
        assert!(sas_policy_transition(Some(4), None, false).is_err());
        assert!(
            sas_policy_transition(
                None,
                Some(SasPolicyState {
                    version: 2,
                    previous: None
                }),
                true
            )
            .is_err()
        );
    }
    #[test]
    fn sas_policy_unchanged_install_owns_nothing_until_a_repair_changes_policy() {
        for enabled in [1, 3] {
            let (_, state) = sas_policy_transition(Some(enabled), None, false).unwrap();
            assert_eq!(state, None);
            for hardened in [None, Some(0)] {
                // An administrator's later hardening survives uninstall when
                // install never changed the value and owns no record.
                assert_eq!(
                    sas_policy_transition(hardened, state, true).unwrap(),
                    (hardened, None)
                );
                let (repaired, record) = sas_policy_transition(hardened, state, false).unwrap();
                assert_eq!(repaired, Some(1));
                assert_eq!(record.unwrap().previous, hardened);
                assert_eq!(
                    sas_policy_transition(Some(1), record, false).unwrap(),
                    (Some(1), record)
                );
                assert_eq!(
                    sas_policy_transition(Some(3), record, true).unwrap(),
                    (hardened, None)
                );
            }
            // Preserve even an existing record from older installs/repairs.
            let original = Some(SasPolicyState {
                version: 1,
                previous: Some(enabled),
            });
            assert_eq!(
                sas_policy_transition(Some(0), original, false).unwrap(),
                (Some(1), original)
            );
        }
    }
    #[test]
    fn aside_names_preserve_full_filename_and_skip_existing_candidates() {
        use std::path::Path;
        let root = Path::new("install");
        for name in ["LICENSE", "sill-windows.exe", "sill-windows.pdb"] {
            let mut attempted = Vec::new();
            let aside = aside_name(&root.join(name), 42, |candidate| {
                attempted.push(candidate.to_path_buf());
                attempted.len() < 3
            });
            assert_eq!(aside, root.join(format!("{name}-42-2.old")));
            assert_eq!(
                attempted,
                (0..3)
                    .map(|i| root.join(format!("{name}-42-{i}.old")))
                    .collect::<Vec<_>>()
            );
        }
        assert_ne!(
            aside_name(&root.join("a.exe"), 1, |_| false),
            aside_name(&root.join("a.pdb"), 1, |_| false)
        );
    }
    #[test]
    fn published_inf_requires_real_declarations_in_utf16_or_ascii() {
        let inf = include_bytes!("../third_party/virtual-display-driver/MttVDD.inf");
        assert!(is_mtt_inf(inf));
        let text = "[Version]\nCatalogFile=MttVDD.cat\n[Standard.NTamd64]\n%DeviceName%=Install, Root\\MttVDD ; model\n";
        assert!(is_mtt_inf(text.as_bytes()));
        for bad in [
            text.replace("Root\\MttVDD", "Root\\Other"),
            text.replace("MttVDD.cat", "Other.cat"),
            text.replace("%DeviceName%=", ";%DeviceName%="),
            text.replace("CatalogFile=", ";CatalogFile="),
            text.replace("[Standard.NTamd64]", "[Strings]"),
            text.replace("Root\\MttVDD", "Root\\MttVDDExtra"),
        ] {
            assert!(!is_mtt_inf(bad.as_bytes()), "{bad}");
        }
        assert!(!is_mtt_inf(&[0xff, 0xfe, 0]));
    }
    #[test]
    fn driver_store_name_cannot_escape_inf_directory() {
        assert!(valid_package_name("oem0.inf"));
        assert!(valid_package_name("oem12345.inf"));
        for name in [
            "oem.inf",
            "../oem1.inf",
            "oem1.inf\n",
            "C:\\oem1.inf",
            "oem-1.inf",
            "oem1.dll",
        ] {
            assert!(!valid_package_name(name));
        }
    }
    #[test]
    fn installation_and_upgrade_have_same_safe_order() {
        use Step::*;
        let p = plan(false, false);
        assert_eq!(p[0], RequireElevation);
        assert_eq!(p[1], ValidateViewerRuntime);
        assert!(!plan(true, false).contains(&ValidateViewerRuntime));
        for uninstall in [false, true] {
            let steps = plan(uninstall, false);
            assert!(
                steps.iter().position(|s| *s == StopService)
                    < steps.iter().position(|s| *s == StopHost)
            );
        }
        assert!(p.iter().position(|s| *s == StopService) < p.iter().position(|s| *s == CopyFiles));
        assert!(
            p.iter().position(|s| *s == InstallDriver)
                < p.iter().position(|s| *s == DisableDisplay)
        );
        assert_eq!(p.last(), Some(&StartService));
        let p = plan(true, false);
        assert_eq!(p.last(), Some(&RemoveFiles));
        assert!(!p.contains(&PurgeIdentity));
        assert_eq!(plan(true, true).last(), Some(&PurgeIdentity));
        assert!(!plan(false, true).contains(&PurgeIdentity));
    }
}

#[cfg(test)]
mod purge_tests {
    #[test]
    fn host_purge_retains_viewer_marker_and_pairing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("SillWindows");
        std::fs::create_dir_all(root.join("viewer")).unwrap();
        for file in [
            "identity.dat",
            "viewer/identity.dat",
            "viewer/hosts.json",
            "viewer/.migrated-v1",
        ] {
            std::fs::write(root.join(file), b"data").unwrap();
        }
        super::purge_host_data(&root).unwrap();
        assert!(!root.join("identity.dat").exists());
        for file in [
            "viewer/identity.dat",
            "viewer/hosts.json",
            "viewer/.migrated-v1",
        ] {
            assert_eq!(std::fs::read(root.join(file)).unwrap(), b"data");
        }
        super::purge_host_data(&root).unwrap();
    }
}
