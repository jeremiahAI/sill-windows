//! The staging monitor. Privileged PnP/config operations run only in the service;
//! The interactive host reads CCD topology and makes two scoped repairs (Win+P Extend, MttVDD-only resize); see docs/STAGE4.md.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}
impl Mode {
    pub fn valid(self) -> bool {
        (800..=4096).contains(&self.width)
            && (800..=4096).contains(&self.height)
            && matches!(self.fps, 60 | 120)
    }
    pub fn contains(self, other: Self) -> bool {
        self.width >= other.width && self.height >= other.height && self.fps == other.fps
    }
    pub fn grow(self, other: Self) -> Self {
        Self {
            width: self.width.max(other.width),
            height: self.height.max(other.height),
            fps: other.fps,
        }
    }
}
/// Swift CaptureScale.swift VirtualDisplaySize.envelope, in Windows pixels.
/// Include the app's current size so a large app minimum does not require two device cycles.
pub fn envelope(panel: Option<(f64, f64)>, own: (u32, u32), fps: u32) -> Mode {
    let clamp = |n: f64| n.ceil().clamp(800., 4096.) as u32;
    let (w, h) = match panel.filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0. && *h > 0.) {
        Some((w, h)) => {
            let side = (w.max(h) / 0.5).ceil();
            (side, side)
        }
        None => (own.0 as f64, own.1 as f64),
    };
    Mode {
        width: clamp(w.max(own.0 as f64)),
        height: clamp(h.max(own.1 as f64)),
        fps: if fps > 60 { 120 } else { 60 },
    }
}
pub fn settings_xml(mode: Mode) -> anyhow::Result<String> {
    anyhow::ensure!(mode.valid(), "invalid virtual display mode");
    let mut sizes = vec![
        (mode.width, mode.height),
        (1280, 800),
        (1920, 1080),
        (2560, 1440),
        (3840, 2160),
    ];
    let mut seen = std::collections::BTreeSet::new();
    sizes.retain(|size| seen.insert(*size));
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<vdd_settings>\n<monitors><count>1</count></monitors>\n<gpu><friendlyname>default</friendlyname></gpu>\n<global><g_refresh_rate>120</g_refresh_rate></global>\n<resolutions>\n",
    );
    for (width, height) in sizes {
        xml.push_str(&format!("<resolution><width>{width}</width><height>{height}</height><refresh_rate>60</refresh_rate></resolution>\n"));
    }
    xml.push_str("</resolutions>\n<options><logging>false</logging><debuglogging>false</debuglogging><HardwareCursor>true</HardwareCursor><SDR10bit>false</SDR10bit><HDRPlus>false</HDRPlus></options>\n</vdd_settings>\n");
    Ok(xml)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
#[cfg(any(windows, test))]
mod topology {
    use super::*;
    // CCD ABI: path = 18 DWORDs, mode = 16 DWORDs aligned for UINT64.
    // Integer views let the read-only decoder run in platform-free tests.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct CcdPath(pub(super) [u32; 18]);
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct CcdMode(pub(super) [u32; 16]);
    impl CcdPath {
        pub(super) fn active(&self) -> bool {
            self.0[17] & 1 != 0
        }
        fn virtual_mode(&self) -> bool {
            self.0[17] & 8 != 0 // DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE
        }
        fn source(&self) -> [u32; 3] {
            [self.0[0], self.0[1], self.0[2]]
        }
        fn target(&self) -> [u32; 3] {
            [self.0[5], self.0[6], self.0[7]]
        }
        fn source_index(&self) -> Option<usize> {
            let (index, invalid) = if self.virtual_mode() {
                (self.0[3] >> 16, 0xffff)
            } else {
                (self.0[3], u32::MAX)
            };
            (index != invalid).then_some(index as usize)
        }
        fn clones(&self, other: &Self) -> bool {
            self.source() == other.source()
                || (self.virtual_mode()
                    && other.virtual_mode()
                    && self.0[..2] == other.0[..2]
                    && self.0[3] & 0xffff != 0xffff
                    && self.0[3] & 0xffff == other.0[3] & 0xffff)
        }
    }
    pub(super) fn source_rect(path: &CcdPath, modes: &[CcdMode]) -> anyhow::Result<Rect> {
        let m = path
            .source_index()
            .and_then(|i| modes.get(i))
            .ok_or_else(|| anyhow::anyhow!("missing CCD source mode"))?;
        anyhow::ensure!(
            m.0[0] == 1 && [m.0[2], m.0[3], m.0[1]] == path.source(),
            "invalid CCD source mode"
        );
        let (x, y) = (m.0[7] as i32, m.0[8] as i32);
        anyhow::ensure!(m.0[4] > 0 && m.0[5] > 0, "empty CCD source mode");
        Ok(Rect {
            left: x,
            top: y,
            right: x
                .checked_add(i32::try_from(m.0[4])?)
                .ok_or_else(|| anyhow::anyhow!("CCD overflow"))?,
            bottom: y
                .checked_add(i32::try_from(m.0[5])?)
                .ok_or_else(|| anyhow::anyhow!("CCD overflow"))?,
        })
    }
    /// Windows duplicated the monitor (Win+P "Duplicate") or placed it over a real display.
    #[derive(Debug)]
    pub struct Cloned;
    impl std::fmt::Display for Cloned {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("MttVDD monitor is cloned or overlaps another display")
        }
    }
    impl std::error::Error for Cloned {}
    /// Windows restored a smaller mode it remembered for this monitor set.
    #[derive(Debug)]
    pub struct TooSmall;
    impl std::fmt::Display for TooSmall {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("MttVDD desktop rectangle is smaller than the requested envelope")
        }
    }
    impl std::error::Error for TooSmall {}
    pub(super) fn overlaps(a: &Rect, b: &Rect) -> bool {
        !(a.left >= b.right || b.left >= a.right || a.top >= b.bottom || b.top >= a.bottom)
    }
    pub(super) fn extended_rect(
        paths: &[CcdPath],
        modes: &[CcdMode],
        index: usize,
        envelope: Mode,
    ) -> anyhow::Result<Rect> {
        let path = paths
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("missing MttVDD target"))?;
        anyhow::ensure!(path.active(), "MttVDD monitor is not active/extended");
        let rect = source_rect(path, modes)?;
        for other in paths
            .iter()
            .filter(|p| p.active() && p.target() != path.target())
        {
            let r = source_rect(other, modes)?;
            if path.clones(other) || overlaps(&rect, &r) {
                return Err(Cloned.into());
            }
        }
        // The driver can advertise fractional refresh rates. Only the desktop
        // size determines whether the envelope fits; never require exact Hz.
        if i64::from(rect.right) - i64::from(rect.left) < i64::from(envelope.width)
            || i64::from(rect.bottom) - i64::from(rect.top) < i64::from(envelope.height)
        {
            return Err(TooSmall.into());
        }
        Ok(rect)
    }
    // QDC_ALL_PATHS includes alternative inactive paths to active targets.
    // Count targets, not paths; an active route wins over those alternatives.
    pub(super) fn single_real_target(paths: &[CcdPath]) -> bool {
        let active: std::collections::BTreeSet<_> = paths
            .iter()
            .filter(|p| p.active())
            .map(CcdPath::target)
            .collect();
        active.len() == 1
            && !paths
                .iter()
                .any(|p| p.0[15] != 0 && !p.active() && !active.contains(&p.target()))
    }
    pub(super) fn resize_fits(current: Rect, mode: Mode, real: &[([u32; 3], Rect)]) -> bool {
        if !mode.valid() {
            return false;
        }
        let Some(right) = current.left.checked_add(mode.width as i32) else {
            return false;
        };
        let Some(bottom) = current.top.checked_add(mode.height as i32) else {
            return false;
        };
        let grown = Rect {
            right,
            bottom,
            ..current
        };
        real.iter().all(|(_, r)| !overlaps(&grown, r))
    }
    // EnumDisplaySettingsEx exposes integer Hz (119 for some 119.88 Hz modes).
    // Keep the helper fractional so the selection policy is testable directly.
    pub(super) fn pick_mode(modes: &[(u32, u32, f64)], wanted: Mode) -> Option<usize> {
        modes
            .iter()
            .enumerate()
            .filter(|(_, (w, h, hz))| {
                *w == wanted.width
                    && *h == wanted.height
                    && hz.is_finite()
                    && (*hz - f64::from(wanted.fps)).abs() <= 1.
            })
            .min_by(|(_, a), (_, b)| {
                (a.2 - f64::from(wanted.fps))
                    .abs()
                    .total_cmp(&(b.2 - f64::from(wanted.fps)).abs())
            })
            .map(|(index, _)| index)
    }
    pub(super) fn real_rects(
        paths: &[CcdPath],
        modes: &[CcdMode],
    ) -> anyhow::Result<Vec<([u32; 3], Rect)>> {
        let mut rects = paths
            .iter()
            .filter(|p| p.active())
            .map(|p| Ok((p.target(), source_rect(p, modes)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        rects.sort_unstable_by_key(|(target, _)| *target);
        rects.dedup();
        Ok(rects)
    }
}
#[cfg(any(windows, test))]
use topology::*;

#[cfg(windows)]
mod platform {
    use super::*;
    use anyhow::{Context, Result, ensure};
    use std::path::{Path, PathBuf};
    use windows::{
        Win32::{
            Devices::{DeviceAndDriverInstallation::*, Display::*},
            Foundation::*,
            System::Registry::*,
        },
        core::{PCWSTR, w},
    };
    pub const HARDWARE_ID: &str = r"Root\MttVDD";
    pub const DISPLAY_CLASS: windows::core::GUID =
        windows::core::GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);
    pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }
    pub fn string(s: &[u16]) -> String {
        String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
    }
    pub struct DeviceSet(pub HDEVINFO);
    impl Drop for DeviceSet {
        fn drop(&mut self) {
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
    /// Match the exact MULTI_SZ hardware ID, never a friendly-name substring.
    pub fn devices_with_presence(present: bool) -> Result<(DeviceSet, Vec<SP_DEVINFO_DATA>)> {
        unsafe {
            let set = DeviceSet(SetupDiGetClassDevsW(
                Some(&DISPLAY_CLASS),
                PCWSTR::null(),
                None,
                if present {
                    DIGCF_PRESENT
                } else {
                    SETUP_DI_GET_CLASS_DEVS_FLAGS(0)
                },
            )?);
            let mut out = vec![];
            for i in 0.. {
                let mut data = SP_DEVINFO_DATA {
                    cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                if let Err(e) = SetupDiEnumDeviceInfo(set.0, i, &mut data) {
                    if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                        break;
                    }
                    return Err(e.into());
                }
                let mut bytes = [0u8; 8192];
                if SetupDiGetDeviceRegistryPropertyW(
                    set.0,
                    &data,
                    SPDRP_HARDWAREID,
                    None,
                    Some(&mut bytes),
                    None,
                )
                .is_ok()
                {
                    let words: Vec<u16> = bytes
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .collect();
                    if words
                        .split(|c| *c == 0)
                        .any(|s| String::from_utf16_lossy(s).eq_ignore_ascii_case(HARDWARE_ID))
                    {
                        out.push(data);
                    }
                }
            }
            Ok((set, out))
        }
    }
    pub fn devices() -> Result<(DeviceSet, Vec<SP_DEVINFO_DATA>)> {
        devices_with_presence(true)
    }
    pub fn device_name() -> Result<String> {
        let (set, devices) = devices()?;
        ensure!(
            devices.len() == 1,
            "Sill needs exactly one Root\\MttVDD device; found {}. Run sill-windows install.",
            devices.len()
        );
        unsafe {
            let mut status = CM_DEVNODE_STATUS_FLAGS::default();
            let mut problem = CM_PROB::default();
            ensure!(
                CM_Get_DevNode_Status(&mut status, &mut problem, devices[0].DevInst, 0)
                    == CR_SUCCESS,
                "cannot read virtual display driver status"
            );
            ensure!(
                problem.0 == 0 || problem == CM_PROB_DISABLED,
                "virtual display driver has Windows problem code {}. Run sill-windows install; a reboot may be needed.",
                problem.0
            );
        }
        let mut name = [0u16; 512];
        unsafe {
            SetupDiGetDeviceInstanceIdW(set.0, &devices[0], Some(&mut name), None)?;
        }
        Ok(string(&name))
    }
    pub fn set_enabled(enabled: bool) -> Result<()> {
        let (set, devices) = devices()?;
        // Off is also used during cleanup of an incomplete install.
        ensure!(
            !enabled || devices.len() == 1,
            "virtual display driver missing or ambiguous; run sill-windows install"
        );
        for data in devices {
            let params = SP_PROPCHANGE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_PROPERTYCHANGE,
                },
                StateChange: if enabled { DICS_ENABLE } else { DICS_DISABLE },
                Scope: DICS_FLAG_GLOBAL,
                HwProfile: 0,
            };
            unsafe {
                SetupDiSetClassInstallParamsW(
                    set.0,
                    Some(&data),
                    Some(&params.ClassInstallHeader),
                    size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                )?;
                SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(&data))?;
            }
        }
        Ok(())
    }
    pub fn config_dir() -> Result<PathBuf> {
        Ok(
            PathBuf::from(std::env::var_os("ProgramFiles").context("ProgramFiles unavailable")?)
                .join("SillWindows")
                .join("vdd"),
        )
    }
    pub fn registry_string(key: PCWSTR, name: PCWSTR, value: Option<&str>) -> Result<()> {
        unsafe {
            let mut handle = HKEY::default();
            if value.is_none() {
                let result = RegOpenKeyExW(
                    HKEY_LOCAL_MACHINE,
                    key,
                    None,
                    KEY_SET_VALUE | KEY_WOW64_64KEY,
                    &mut handle,
                );
                if result == ERROR_FILE_NOT_FOUND {
                    return Ok(());
                }
                result.ok()?;
            } else {
                RegCreateKeyExW(
                    HKEY_LOCAL_MACHINE,
                    key,
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE | KEY_WOW64_64KEY,
                    None,
                    &mut handle,
                    None,
                )
                .ok()?;
            }
            let result = if let Some(value) = value {
                let bytes: Vec<u8> = wide(value).iter().flat_map(|v| v.to_le_bytes()).collect();
                RegSetValueExW(handle, name, None, REG_SZ, Some(&bytes)).ok()
            } else {
                let result = RegDeleteValueW(handle, name);
                if result == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    result.ok()
                }
            };
            let _ = RegCloseKey(handle);
            result?;
        }
        Ok(())
    }
    pub fn remove_empty_driver_key() -> Result<()> {
        unsafe {
            let key = w!("SOFTWARE\\MikeTheTech\\VirtualDisplayDriver");
            let mut handle = HKEY::default();
            let result = RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                key,
                None,
                KEY_READ | KEY_WOW64_64KEY,
                &mut handle,
            );
            if result == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            result.ok()?;
            let (mut subkeys, mut values) = (0, 0);
            let result = RegQueryInfoKeyW(
                handle,
                None,
                None,
                None,
                Some(&mut subkeys),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            );
            let _ = RegCloseKey(handle);
            result.ok()?;
            if subkeys == 0 && values == 0 {
                let result = RegDeleteKeyExW(HKEY_LOCAL_MACHINE, key, KEY_WOW64_64KEY.0, None);
                if result != ERROR_FILE_NOT_FOUND {
                    result.ok()?;
                }
            }
        }
        Ok(())
    }
    /// Protect service-written data from replacement by an unelevated user.
    fn protect_path(path: &Path, directory: bool) -> Result<()> {
        use windows::Win32::{
            Security::{Authorization::*, *},
            Storage::FileSystem::*,
        };
        unsafe {
            let attrs = GetFileAttributesW(PCWSTR(wide(path).as_ptr()));
            ensure!(
                attrs != INVALID_FILE_ATTRIBUTES
                    && attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                    && (attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0) == directory,
                "refusing unsafe install/config path {}",
                path.display()
            );
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let result = SetFileSecurityW(
                PCWSTR(wide(path).as_ptr()),
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            );
            let error = windows::core::Error::from_thread();
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            if !result.as_bool() {
                return Err(error.into());
            }
        }
        Ok(())
    }
    pub fn secure_directory(path: &Path) -> Result<()> {
        if !path.exists() {
            std::fs::create_dir(path)?;
        }
        protect_path(path, true)
    }
    pub fn secure_file(path: &Path) -> Result<()> {
        protect_path(path, false)
    }
    pub fn prepare_config_dir() -> Result<PathBuf> {
        let dir = config_dir()?;
        secure_directory(dir.parent().context("config parent")?)?;
        secure_directory(&dir)?;
        refuse_reparse_tree(&dir)?;
        Ok(dir)
    }
    fn refuse_reparse_tree(dir: &Path) -> Result<()> {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        for item in std::fs::read_dir(dir)? {
            let path = item?.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            ensure!(
                metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
                "refusing reparse point in VDD config: {}",
                path.display()
            );
            if metadata.is_dir() {
                refuse_reparse_tree(&path)?;
            }
        }
        Ok(())
    }
    pub fn write_config(mode: Mode) -> Result<()> {
        let dir = prepare_config_dir()?;
        let temp = dir.join("vdd_settings.xml.new");
        use std::io::Write;
        if temp.exists() {
            std::fs::remove_file(&temp)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        file.write_all(settings_xml(mode)?.as_bytes())?;
        file.sync_all()?;
        drop(file);
        secure_file(&temp)?;
        unsafe {
            use windows::Win32::Storage::FileSystem::*;
            MoveFileExW(
                PCWSTR(wide(&temp).as_ptr()),
                PCWSTR(wide(dir.join("vdd_settings.xml")).as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )?;
        }
        registry_string(
            w!("SOFTWARE\\MikeTheTech\\VirtualDisplayDriver"),
            w!("VDDPATH"),
            Some(dir.to_str().context("non-Unicode VDD path")?),
        )
    }
    // Query writes into integer buffers; the decoder only reads them.
    const _: () = assert!(size_of::<CcdPath>() == size_of::<DISPLAYCONFIG_PATH_INFO>());
    const _: () = assert!(size_of::<CcdMode>() == size_of::<DISPLAYCONFIG_MODE_INFO>());
    const _: () = assert!(align_of::<CcdPath>() >= align_of::<DISPLAYCONFIG_PATH_INFO>());
    const _: () = assert!(align_of::<CcdMode>() >= align_of::<DISPLAYCONFIG_MODE_INFO>());
    const _: () = {
        assert!(std::mem::offset_of!(DISPLAYCONFIG_PATH_INFO, targetInfo) == 20);
        assert!(std::mem::offset_of!(DISPLAYCONFIG_PATH_INFO, flags) == 68);
        assert!(std::mem::offset_of!(DISPLAYCONFIG_PATH_TARGET_INFO, refreshRate) == 28);
        assert!(std::mem::offset_of!(DISPLAYCONFIG_MODE_INFO, Anonymous) == 16);
        assert!(std::mem::offset_of!(DISPLAYCONFIG_SOURCE_MODE, position) == 12);
    };
    fn query(scope: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<(Vec<CcdPath>, Vec<CcdMode>)> {
        // Older Windows rejects the awareness flags. Drop refresh awareness
        // first, then virtual-mode awareness, and only on INVALID_PARAMETER.
        'awareness: for flags in [
            scope | QDC_VIRTUAL_MODE_AWARE | QDC_VIRTUAL_REFRESH_RATE_AWARE,
            scope | QDC_VIRTUAL_MODE_AWARE,
            scope,
        ] {
            unsafe {
                for _ in 0..5 {
                    let (mut np, mut nm) = (0, 0);
                    let size_result = GetDisplayConfigBufferSizes(flags, &mut np, &mut nm);
                    if size_result == ERROR_INVALID_PARAMETER {
                        continue 'awareness;
                    }
                    size_result.ok()?;
                    let mut paths = vec![CcdPath::default(); np as usize];
                    let mut modes = vec![CcdMode::default(); nm as usize];
                    let result = QueryDisplayConfig(
                        flags,
                        &mut np,
                        paths.as_mut_ptr().cast(),
                        &mut nm,
                        modes.as_mut_ptr().cast(),
                        None,
                    );
                    if result == ERROR_INVALID_PARAMETER {
                        continue 'awareness;
                    }
                    if result == ERROR_INSUFFICIENT_BUFFER {
                        continue;
                    }
                    result.ok()?;
                    paths.truncate(np as usize);
                    modes.truncate(nm as usize);
                    return Ok((paths, modes));
                }
                anyhow::bail!("display topology kept changing");
            }
        }
        anyhow::bail!("Windows rejected the display topology query")
    }
    fn adapter_path(path: &CcdPath) -> Result<String> {
        let mut name = DISPLAYCONFIG_ADAPTER_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
                adapterId: LUID {
                    LowPart: path.0[5],
                    HighPart: path.0[6] as i32,
                },
                id: path.0[7],
            },
            ..Default::default()
        };
        unsafe {
            WIN32_ERROR(DisplayConfigGetDeviceInfo(&mut name.header) as u32).ok()?;
        }
        Ok(string(&name.adapterDevicePath))
    }
    fn source_name(path: &CcdPath) -> Result<String> {
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: LUID {
                    LowPart: path.0[0],
                    HighPart: path.0[1] as i32,
                },
                id: path.0[2],
            },
            ..Default::default()
        };
        unsafe {
            WIN32_ERROR(DisplayConfigGetDeviceInfo(&mut name.header) as u32).ok()?;
        }
        Ok(string(&name.viewGdiDeviceName))
    }
    fn is_virtual_path(path: &CcdPath, instance: &str) -> Result<bool> {
        let prefix = format!(r"\\?\{}#{{", instance.replace('\\', "#")).to_ascii_lowercase();
        Ok(adapter_path(path)?
            .to_ascii_lowercase()
            .starts_with(&prefix))
    }
    fn virtual_path(paths: &[CcdPath], instance: &str) -> Result<usize> {
        let mut matches = vec![];
        for (i, path) in paths.iter().enumerate() {
            if path.active() && is_virtual_path(path, instance)? {
                matches.push(i);
            }
        }
        ensure!(
            matches.len() == 1,
            "MttVDD monitor is not uniquely active/extended in this Windows session"
        );
        Ok(matches[0])
    }
    pub fn adapter(instance: &str) -> Result<String> {
        (|| {
            let (paths, _) = query(QDC_ONLY_ACTIVE_PATHS)?;
            source_name(&paths[virtual_path(&paths, instance)?])
        })()
        .map_err(DisplayUnavailable::other)
    }
    /// A topology failure is a capability failure, distinct from an app refusing
    /// to move. Keep availability false until a new source/off-on retries it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Unavailable {
        Cloned,
        TooSmall,
        Other,
    }
    #[derive(Debug)]
    pub struct DisplayUnavailable {
        error: anyhow::Error,
        pub kind: Unavailable,
        // From the same CCD query that diagnosed TooSmall; no second lookup.
        pub resize: Option<(String, Rect)>,
    }
    impl DisplayUnavailable {
        pub fn other(error: impl Into<anyhow::Error>) -> anyhow::Error {
            Self {
                error: error.into(),
                kind: Unavailable::Other,
                resize: None,
            }
            .into()
        }
    }
    impl std::fmt::Display for DisplayUnavailable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Virtual Display unavailable: {}", self.error)
        }
    }
    impl std::error::Error for DisplayUnavailable {}
    pub fn require_local_session() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return Err(DisplayUnavailable::other(anyhow::anyhow!(
                "Virtual Display requires a local Windows session"
            )));
        }
        Ok(())
    }
    pub fn active_display(instance: &str, envelope: Mode) -> Result<(String, Rect)> {
        let mut resize = None;
        (|| {
            let (paths, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
            let index = virtual_path(&paths, instance)?;
            let gdi = source_name(&paths[index])?;
            if let Ok(rect) = source_rect(&paths[index], &modes) {
                resize = Some((gdi.clone(), rect));
            }
            let rect = extended_rect(&paths, &modes, index, envelope)?;
            Ok((gdi, rect))
        })()
        .map_err(|error: anyhow::Error| {
            let kind = if error.is::<Cloned>() {
                Unavailable::Cloned
            } else if error.is::<TooSmall>() {
                Unavailable::TooSmall
            } else {
                Unavailable::Other
            };
            DisplayUnavailable {
                error,
                kind,
                resize: if kind == Unavailable::TooSmall {
                    resize
                } else {
                    None
                },
            }
            .into()
        })
    }
    /// Win+P Extend, with no path/mode arrays. Windows chooses and remembers
    /// topology; callers must enforce the single-real-target guard and check
    /// real rectangles afterward. This does not prove HDR/DRR invariance.
    pub fn extend_desktop() -> Result<()> {
        unsafe {
            WIN32_ERROR(SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) as u32)
                .ok()
                .context("SetDisplayConfig(SDC_TOPOLOGY_EXTEND)")
                .map_err(DisplayUnavailable::other)?;
        }
        Ok(())
    }
    /// Apply an enumerated MttVDD mode without DM_POSITION or database writes.
    /// Refuse growth into a real rectangle; callers must still check real
    /// topology afterward. Lock/UAC can revert this temporary mode.
    pub fn resize_virtual(
        gdi_name: &str,
        mode: Mode,
        current: Rect,
        real: &RealTopology,
    ) -> Result<()> {
        resize_virtual_mode(gdi_name, mode, current, real).map_err(DisplayUnavailable::other)
    }
    fn resize_virtual_mode(
        gdi_name: &str,
        mode: Mode,
        current: Rect,
        real: &RealTopology,
    ) -> Result<()> {
        use windows::Win32::Graphics::Gdi::*;
        ensure!(mode.valid(), "invalid virtual display resize mode");
        ensure!(
            resize_fits(current, mode, &real.rects),
            "growing the virtual display here would overlap a real display; adjust the layout in Windows Display settings"
        );
        let name = wide(gdi_name);
        let mut modes = Vec::new();
        for index in 0.. {
            let mut devmode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(name.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(index),
                    &mut devmode,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
            }
            .as_bool()
            {
                break;
            }
            modes.push(devmode);
        }
        let candidates: Vec<_> = modes
            .iter()
            .map(|m| {
                (
                    m.dmPelsWidth,
                    m.dmPelsHeight,
                    f64::from(m.dmDisplayFrequency),
                )
            })
            .collect();
        let index = pick_mode(&candidates, mode)
            .context("no matching virtual display size/refresh mode")?;
        let mut devmode = modes[index];
        devmode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        let result = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(name.as_ptr()),
                Some(&devmode),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        ensure!(
            result == DISP_CHANGE_SUCCESSFUL,
            "ChangeDisplaySettingsEx({gdi_name}, {}x{}@{}) returned {}",
            mode.width,
            mode.height,
            devmode.dmDisplayFrequency,
            result.0
        );
        Ok(())
    }
    /// Resolve the exact active CCD source against the driver's device identity.
    /// The secure helper fails closed if topology/identity cannot be established.
    pub fn real_source(name: &str) -> Result<bool> {
        let (set, nodes) = devices()?;
        let mut instances = Vec::new();
        for node in nodes {
            let mut name = [0u16; 512];
            unsafe {
                SetupDiGetDeviceInstanceIdW(set.0, &node, Some(&mut name), None)?;
            }
            instances.push(string(&name));
        }
        let (paths, _) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let mut found = false;
        for path in paths.iter().filter(|p| p.active()) {
            if source_name(path)?.eq_ignore_ascii_case(name) {
                for instance in &instances {
                    if is_virtual_path(path, instance)? {
                        return Ok(false);
                    }
                }
                found = true;
            }
        }
        Ok(found)
    }
    pub struct RealTopology {
        rects: Vec<([u32; 3], Rect)>,
        extend_safe: bool,
    }
    impl RealTopology {
        pub fn can_extend(&self) -> bool {
            self.extend_safe
        }
    }
    pub fn real_topology() -> Result<RealTopology> {
        let instance = device_name()?;
        let (paths, modes) = query(QDC_ALL_PATHS)?;
        let mut real = vec![];
        for path in paths {
            if !is_virtual_path(&path, &instance)? {
                real.push(path);
            }
        }
        Ok(RealTopology {
            rects: real_rects(&real, &modes)?,
            extend_safe: single_real_target(&real),
        })
    }
    /// Compare active real targets/rectangles, ignoring mode-index renumbering.
    /// This cannot detect changes to primary designation, HDR or DRR metadata.
    pub fn verify_real_topology(before: &RealTopology) -> Result<()> {
        let after = real_topology()?;
        ensure!(
            before.rects == after.rects,
            "Windows changed real display targets or rectangles after enabling MttVDD"
        );
        Ok(())
    }
    pub fn inf_path(root: &Path) -> PathBuf {
        root.join("driver").join("MttVDD.inf")
    }
}
#[cfg(windows)]
pub use platform::*;

#[cfg(test)]
mod tests {
    use super::*;
    fn source_mode(adapter: u32, id: u32, rect: Rect) -> CcdMode {
        let mut m = CcdMode([0xabcddcba; 16]); // unused union storage is ignored
        m.0[..9].copy_from_slice(&[
            1,
            id,
            adapter,
            0,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
            4,
            rect.left as u32,
            rect.top as u32,
        ]);
        m
    }
    fn path(adapter: u32, id: u32, index: u32, active: bool) -> CcdPath {
        let mut p = CcdPath([0; 18]);
        p.0[..9].copy_from_slice(&[adapter, 0, id, index, 1, adapter, 0, id, u32::MAX]);
        p.0[10] = 1;
        p.0[11] = 1;
        p.0[12] = 60;
        p.0[13] = 1;
        p.0[15] = 1;
        p.0[17] = u32::from(active);
        p
    }
    fn rect(left: i32, top: i32, width: i32, height: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }
    fn requested() -> Mode {
        Mode {
            width: 1600,
            height: 1600,
            fps: 120,
        }
    }
    #[test]
    fn extend_requires_one_active_real_target_and_no_inactive_connected_target() {
        let active = path(1, 0, 0, true);
        let mut alternative = active;
        alternative.0[17] = 0;
        alternative.0[2] = 9; // alternate source route to the same target
        assert!(single_real_target(&[active, active, alternative]));
        assert!(!single_real_target(&[]));
        let mut second = path(2, 0, 1, false);
        assert!(!single_real_target(&[active, second, second]));
        assert!(!single_real_target(&[second]));
        second.0[15] = 0; // genuinely disconnected
        assert!(single_real_target(&[active, second]));
        second.0[17] = 1;
        assert!(!single_real_target(&[active, second]));
        let mut cloned = active;
        cloned.0[7] = 2;
        assert!(!single_real_target(&[active, cloned]));
    }
    #[test]
    fn resize_refuses_growth_into_real_displays_at_any_origin() {
        let real = [([1, 0, 0], rect(0, 0, 1920, 1080))];
        let mode = requested();
        assert!(resize_fits(rect(1920, 0, 800, 800), mode, &real));
        assert!(resize_fits(rect(-1600, 0, 800, 800), mode, &real));
        assert!(!resize_fits(rect(-800, 0, 800, 800), mode, &real));
        assert!(!resize_fits(rect(0, -800, 800, 800), mode, &real));
        assert!(resize_fits(rect(-1600, -1600, 800, 800), mode, &real));
        let between = [real[0], ([2, 0, 0], rect(2720, 0, 1920, 1080))];
        assert!(!resize_fits(rect(1920, 0, 800, 800), mode, &between));
        assert!(!resize_fits(
            Rect {
                left: i32::MAX,
                ..Rect::default()
            },
            mode,
            &real
        ));
    }
    #[test]
    fn mode_pick_requires_exact_size_and_nearest_compatible_refresh() {
        let mode = requested();
        let candidates = [
            (1920, 1080, 120.),
            (1600, 1600, 60.),
            (1600, 1600, 119.),
            (1600, 1600, 119.88),
        ];
        assert_eq!(pick_mode(&candidates, mode), Some(3));
        assert_eq!(pick_mode(&candidates[..3], mode), Some(2));
        assert_eq!(pick_mode(&candidates[..2], mode), None);
        let mut exact = candidates.to_vec();
        exact.push((1600, 1600, 120.));
        assert_eq!(pick_mode(&exact, mode), Some(4));
        let sixty = Mode { fps: 60, ..mode };
        assert_eq!(pick_mode(&[(1600, 1600, 59.)], sixty), Some(0));
        assert_eq!(pick_mode(&[(1600, 1600, 60.)], sixty), Some(0));
        assert_eq!(pick_mode(&[(1600, 1600, 118.88)], mode), None);
        assert_eq!(pick_mode(&[(1600, 1600, f64::NAN)], mode), None);
    }
    #[test]
    fn ccd_reads_legacy_and_split_source_indices_at_windows_position() {
        let r = rect(-2400, -1800, 1800, 1800);
        let modes = [source_mode(3, 7, r)];
        let legacy = path(3, 7, 0, true);
        assert_eq!(source_rect(&legacy, &modes).unwrap(), r);
        let mut aware = legacy;
        aware.0[17] |= 8 | 16; // virtual mode + boosted refresh rate
        aware.0[3] = 0xffff; // high half: source index 0; low: no clone group
        aware.0[8] = (5 << 16) | 4; // target/desktop indices are not source indices
        assert_eq!(source_rect(&aware, &modes).unwrap(), r);
        aware.0[3] = (1 << 16) | 0xffff;
        let renumbered = [CcdMode::default(), modes[0]];
        assert_eq!(source_rect(&aware, &renumbered).unwrap(), r);
        aware.0[3] = 0xffff_0001; // invalid source, valid clone group
        assert!(source_rect(&aware, &modes).is_err());
        assert!(source_rect(&path(3, 7, u32::MAX, true), &modes).is_err());
    }
    #[test]
    fn ccd_accepts_extended_envelope_with_fractional_rate_without_mutation() {
        let r = rect(-1800, -1800, 1800, 1800);
        let modes = [
            source_mode(1, 0, rect(0, 0, 1920, 1080)),
            source_mode(2, 0, r),
        ];
        let mut paths = [path(1, 0, 0, true), path(2, 0, 1, true)];
        paths[1].0[12] = 119_999;
        paths[1].0[13] = 1000; // 119.999 Hz is valid for a 120 FPS request
        let original = (paths, modes);
        assert_eq!(extended_rect(&paths, &modes, 1, requested()).unwrap(), r);
        // A valid independent source can be at the primary origin, too.
        let primary_modes = [
            source_mode(1, 0, rect(1800, 0, 1920, 1080)),
            source_mode(2, 0, rect(0, 0, 1800, 1800)),
        ];
        assert_eq!(
            extended_rect(&paths, &primary_modes, 1, requested())
                .unwrap()
                .left,
            0
        );
        assert_eq!((paths, modes), original);
    }
    #[test]
    fn ccd_refuses_inactive_cloned_overlapping_or_small_virtual_desktops() {
        let real = path(1, 0, 0, true);
        let virtual_path = path(2, 0, 1, true);
        let modes = [
            source_mode(1, 0, rect(0, 0, 1920, 1080)),
            source_mode(2, 0, rect(1920, 0, 1600, 1600)),
        ];
        let mut inactive = virtual_path;
        inactive.0[17] = 0;
        let cloned_err = |r: anyhow::Result<Rect>| r.unwrap_err().is::<Cloned>();
        let small_err = |r: anyhow::Result<Rect>| r.unwrap_err().is::<TooSmall>();
        assert!(!cloned_err(extended_rect(
            &[real, inactive],
            &modes,
            1,
            requested()
        )));
        let mut cloned = real;
        cloned.0[7] = 1;
        assert!(cloned_err(extended_rect(
            &[real, cloned],
            &modes,
            1,
            requested()
        )));
        let mut overlap = modes;
        overlap[1] = source_mode(2, 0, rect(0, 0, 1920, 1080));
        assert!(cloned_err(extended_rect(
            &[real, virtual_path],
            &overlap,
            1,
            requested()
        )));
        for (w, h) in [(1599, 1600), (1600, 1599)] {
            let mut small = modes;
            small[1] = source_mode(2, 0, rect(1920, 0, w, h));
            assert!(small_err(extended_rect(
                &[real, virtual_path],
                &small,
                1,
                requested()
            )));
        }
        // Distinct sources on one adapter can also share a virtual clone group.
        let mut group = [real, path(1, 1, 1, true)];
        for (i, p) in group.iter_mut().enumerate() {
            p.0[17] |= 8;
            p.0[3] = ((i as u32) << 16) | 3;
        }
        let grouped_modes = [modes[0], source_mode(1, 1, rect(1920, 0, 1600, 1600))];
        assert!(cloned_err(extended_rect(
            &group,
            &grouped_modes,
            1,
            requested()
        )));
    }
    fn words<const N: usize>(hex: &str) -> [u32; N] {
        let v: Vec<u32> = hex
            .split(' ')
            .map(|w| u32::from_str_radix(w, 16).unwrap())
            .collect();
        v.try_into().unwrap()
    }
    #[test]
    fn duplicate_then_extend() {
        // QueryDisplayConfig(ONLY_ACTIVE|VIRTUAL_MODE|VIRTUAL_REFRESH) on the test PC:
        // AMD panel 3840x2160 plus MttVDD, first Windows' Duplicate, then after Win+P Extend.
        let paths = [
            CcdPath(words(
                "1053c 0 0 1ffff 1 1053c 0 200 2 80000000 1 1 3c 1 1 1 1 9",
            )),
            CcdPath(words(
                "4e034239 0 0 4ffff 1 4e034239 0 100 30005 5 1 1 3c 1 1 1 1 9",
            )),
        ];
        let mut modes = [
            CcdMode(words(
                "2 200 1053c 0 1fc98320 0 1fc98320 fa0 3c 1 f00 870 fa0 8ae ff 1",
            )),
            CcdMode(words("1 0 1053c 0 f00 870 4 0 0 0 0 0 0 0 0 0")),
            CcdMode(words("3 200 1053c 0 f00 870 0 0 f00 870 0 0 f00 870 0 0")),
            CcdMode(words(
                "2 100 4e034239 0 1da9c000 0 1fa40 1 3c 1 f00 870 f00 870 100ff 1",
            )),
            CcdMode(words("1 0 4e034239 0 f00 870 4 0 0 0 0 0 0 0 0 0")),
        ];
        let want = Mode {
            width: 1920,
            height: 1080,
            fps: 60,
        };
        assert!(
            extended_rect(&paths, &modes, 1, want)
                .unwrap_err()
                .is::<Cloned>()
        );
        let real = real_rects(&paths[..1], &modes).unwrap();
        assert!(single_real_target(&paths[..1]));
        modes[4] = CcdMode(words("1 0 4e034239 0 780 438 4 f00 0 0 0 0 0 0 0 0"));
        assert_eq!(
            extended_rect(&paths, &modes, 1, want).unwrap(),
            rect(3840, 0, 1920, 1080)
        );
        assert_eq!(real, real_rects(&paths[..1], &modes).unwrap());
        let big = Mode {
            width: 3384,
            height: 3384,
            fps: 60,
        };
        assert!(
            extended_rect(&paths, &modes, 1, big)
                .unwrap_err()
                .is::<TooSmall>()
        );
        assert!(!single_real_target(&paths));
    }
    #[test]
    fn ccd_refuses_missing_mismatched_empty_and_overflowing_modes() {
        let p = path(2, 0, 0, true);
        assert!(source_rect(&p, &[]).is_err());
        let m = source_mode(1, 0, rect(0, 0, 1600, 1600));
        assert!(source_rect(&p, &[m]).is_err());
        let m = source_mode(2, 0, rect(0, 0, 0, 1600));
        assert!(source_rect(&p, &[m]).is_err());
        let mut m = source_mode(2, 0, rect(0, 0, 1600, 1600));
        m.0[7] = i32::MAX as u32;
        assert!(source_rect(&p, &[m]).is_err());
    }
    #[test]
    fn real_rect_snapshot_ignores_mode_renumbering_and_detects_rect_changes() {
        let paths = [path(1, 0, 0, true), path(2, 0, 1, true)];
        let modes = [
            source_mode(1, 0, rect(0, 0, 1920, 1080)),
            source_mode(2, 0, rect(-2560, -1440, 2560, 1440)),
        ];
        let before = real_rects(&paths, &modes).unwrap();
        let mut after = [paths[1], paths[0]];
        after[0].0[17] |= 8;
        after[0].0[3] = 0xffff;
        after[1].0[3] = 1;
        let mut renumbered = [modes[1], modes[0]];
        assert_eq!(before, real_rects(&after, &renumbered).unwrap());
        renumbered[0].0[7] += 1;
        assert_ne!(before, real_rects(&after, &renumbered).unwrap());
        assert_ne!(before, real_rects(&after[..1], &renumbered).unwrap());
    }
    #[test]
    fn envelope_covers_rotations_scale_and_limits() {
        assert_eq!(
            envelope(Some((1133., 744.)), (900, 600), 90),
            Mode {
                width: 2266,
                height: 2266,
                fps: 120
            }
        );
        assert_eq!(envelope(Some((744., 1133.)), (900, 600), 60).width, 2266);
        assert_eq!(envelope(Some((1e300, 1.)), (1, 1), 60).width, 4096);
        assert_eq!(
            envelope(None, (600, 900), 60),
            Mode {
                width: 800,
                height: 900,
                fps: 60
            }
        );
        assert_eq!(envelope(Some((f64::NAN, 2.)), (1000, 900), 60).width, 1000);
        assert_eq!(envelope(Some((800., 600.)), (2400, 900), 60).width, 2400);
    }
    #[test]
    fn xml_is_numeric_one_monitor_and_both_rates() {
        let m = envelope(Some((1133., 744.)), (1, 1), 60);
        let xml = settings_xml(m).unwrap();
        assert!(xml.contains("<count>1</count>"));
        assert!(xml.contains("<width>2266</width><height>2266</height>"));
        assert!(xml.contains("<g_refresh_rate>120</g_refresh_rate>"));
        assert!(settings_xml(Mode { width: 0, ..m }).is_err());
    }
    #[test]
    fn envelope_grows_without_shrinking_and_changes_rate() {
        let m = Mode {
            width: 1600,
            height: 1600,
            fps: 60,
        };
        let next = Mode {
            width: 800,
            height: 2000,
            fps: 120,
        };
        let grown = m.grow(next);
        assert_eq!(grown.width, 1600);
        assert!(grown.contains(next));
    }
}
