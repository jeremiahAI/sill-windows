#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
pub use sill_core::identity::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn load(directory: &Path) -> Result<Identity> {
    // Multiple stream windows may initialize a fresh profile together. Serialize
    // creation so every connection uses the same separate viewer key.
    fs::create_dir_all(directory)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("identity.lock"))?;
    lock.lock()?;
    Identity::load_with_storage(
        directory,
        Storage {
            seal,
            unseal,
            atomic_write,
        },
    )
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    // Unique, mode-600 file; the guard removes it on every failed write/rename.
    let mut temporary = tempfile::Builder::new()
        .prefix(".sill-")
        .tempfile_in(path.parent().unwrap())?;
    let tmp = temporary.path().to_path_buf();
    let file = temporary.as_file_mut();
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(windows)]
    unsafe {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            },
            core::PCWSTR,
        };
        let from: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    #[cfg(not(windows))]
    fs::rename(tmp, path)?;
    Ok(())
}
#[cfg(windows)]
fn protect(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use windows::Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::Cryptography::*,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(result)
    }
}
#[cfg(windows)]
fn seal(bytes: &[u8]) -> Result<Vec<u8>> {
    protect(bytes, true)
}
#[cfg(windows)]
fn unseal(bytes: &[u8]) -> Result<Vec<u8>> {
    protect(bytes, false)
}
#[cfg(not(windows))]
fn seal(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(bytes.to_vec())
}
#[cfg(not(windows))]
fn unseal(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(bytes.to_vec())
}

pub fn write_secret(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, &seal(bytes)?)
}
pub fn read_secret(path: &Path) -> Result<Vec<u8>> {
    unseal(&fs::read(path)?)
}

pub fn default_directory() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let local = known_directory(false)?;
        let directory = local.join("SillWindows/viewer");
        let legacy = vec![
            known_directory(true)?.join("SillViewer"),
            local.join("SillViewer"),
        ];
        migrate(&directory, &legacy)?;
        Ok(directory)
    }
    #[cfg(not(windows))]
    {
        Ok(
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME missing"))?)
                .join("Library/Application Support/SillViewer"),
        )
    }
}

/// A label only; never used for authentication.
pub fn computer_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default()
        });
    let name = sill_core::pairing::safe_text(&name, 64);
    if name.is_empty() {
        "Sill Viewer".into()
    } else {
        name
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_separate_identity() {
        let d = tempfile::tempdir().unwrap();
        let v = load(&d.path().join("viewer")).unwrap();
        let h = load(&d.path().join("host")).unwrap();
        assert_ne!(v.fingerprint, h.fingerprint);
        assert_eq!(
            v.fingerprint,
            load(&d.path().join("viewer")).unwrap().fingerprint
        );
        fs::write(d.path().join("viewer/identity.dat"), b"broken").unwrap();
        assert!(load(&d.path().join("viewer")).is_err());
        let shared = d.path().join("concurrent");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    load(&shared).unwrap().fingerprint
                })
            })
            .collect();
        let fingerprints: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(fingerprints[0], fingerprints[1]);
    }
}

/// Copy once, preserving DPAPI bytes and leaving legacy folders intact. A marker
/// is written last so an interrupted copy can resume without overwriting new data.
pub fn migrate(destination: &Path, legacy: &[PathBuf]) -> Result<()> {
    fs::create_dir_all(destination)?;
    // A named mutex covers all viewer entry points, including logging before GUI startup.
    #[cfg(windows)]
    let _mutex = crate::instance::migration_mutex()?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(destination.join("migrate.lock"))?;
    lock.lock()?;
    let marker = destination.join(".migrated-v1");
    if marker.exists() {
        return Ok(());
    }
    fs::create_dir_all(destination)?;
    for source in legacy {
        if !source.exists() {
            continue;
        }
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file()
                && !name.to_string_lossy().ends_with(".lock")
                && name != ".migrated-v1"
                && !name.to_string_lossy().starts_with(".sill-")
            {
                let target = destination.join(name);
                if !target.exists() {
                    atomic_write(&target, &fs::read(entry.path())?)?;
                }
            }
        }
    }
    atomic_write(&marker, b"1")
}
/// Read only the public identity hint published by the host.
pub fn host_fingerprint(directory: &Path) -> Result<String> {
    let value = fs::read_to_string(directory.join("host-id.txt"))?;
    let value = value.trim();
    decode(value, 32)?;
    Ok(value.to_owned())
}
pub fn local_host_fingerprint() -> Option<String> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    host_fingerprint(&PathBuf::from(local).join("SillWindows")).ok()
}
#[cfg(test)]
mod migration_tests {
    use super::*;
    #[test]
    fn copy_once_resumes_and_preserves_pairing_and_legacy() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("old");
        let logs = tmp.path().join("logs");
        let new = tmp.path().join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let original = load(&old).unwrap();
        fs::write(old.join("hosts.json"), b"paired hosts").unwrap();
        fs::write(logs.join("viewer.log"), b"log").unwrap();
        fs::write(old.join("hosts.lock"), b"stale lock").unwrap();
        let sources = [old.clone(), logs];
        migrate(&new, &sources).unwrap();
        assert_eq!(load(&new).unwrap().fingerprint, original.fingerprint);
        assert_eq!(fs::read(new.join("hosts.json")).unwrap(), b"paired hosts");
        assert!(old.join("hosts.json").exists());
        assert!(!new.join("hosts.lock").exists());
        fs::write(new.join("hosts.json"), b"updated").unwrap();
        fs::remove_file(new.join(".migrated-v1")).unwrap();
        migrate(&new, &sources).unwrap();
        assert_eq!(fs::read(new.join("hosts.json")).unwrap(), b"updated");
        fs::write(old.join("late"), b"late").unwrap();
        migrate(&new, &sources).unwrap();
        assert!(!new.join("late").exists());
    }
    #[test]
    fn local_legacy_identity_and_hosts_migrate_when_roaming_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let roaming = tmp.path().join("roaming");
        let local = tmp.path().join("local");
        let dest = tmp.path().join("new");
        fs::create_dir_all(&roaming).unwrap();
        let old = load(&local).unwrap();
        fs::write(local.join("hosts.json"), b"local paired hosts").unwrap();
        migrate(&dest, &[roaming, local]).unwrap();
        assert_eq!(load(&dest).unwrap().fingerprint, old.fingerprint);
        assert_eq!(
            fs::read(dest.join("hosts.json")).unwrap(),
            b"local paired hosts"
        );
    }
    #[test]
    fn concurrent_migration_is_atomic_and_copies_both_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let roaming = tmp.path().join("roaming");
        let local = tmp.path().join("local");
        let dest = tmp.path().join("new");
        fs::create_dir_all(&roaming).unwrap();
        fs::create_dir_all(&local).unwrap();
        let host = load(&roaming).unwrap();
        fs::write(roaming.join("hosts.json"), b"paired").unwrap();
        fs::write(local.join("viewer.log"), b"log").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let (dest, roaming, local, barrier) = (
                    dest.clone(),
                    roaming.clone(),
                    local.clone(),
                    barrier.clone(),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    migrate(&dest, &[roaming, local]).unwrap();
                    load(&dest).unwrap().fingerprint
                })
            })
            .collect();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), host.fingerprint);
        }
        assert_eq!(fs::read(dest.join("hosts.json")).unwrap(), b"paired");
        assert_eq!(fs::read(dest.join("viewer.log")).unwrap(), b"log");
        assert_eq!(
            fs::read(dest.join("identity.dat")).unwrap(),
            fs::read(roaming.join("identity.dat")).unwrap()
        );
    }
    #[test]
    fn host_certificate_is_read_without_creating_identity() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(host_fingerprint(tmp.path()).is_err());
        assert!(!tmp.path().join("identity.dat").exists());
        let host = load(tmp.path()).unwrap();
        assert!(host_fingerprint(tmp.path()).is_err());
        fs::write(tmp.path().join("host-id.txt"), encode(&host.fingerprint)).unwrap();
        fs::write(tmp.path().join("identity.dat"), b"must not decrypt").unwrap();
        assert_eq!(
            host_fingerprint(tmp.path()).unwrap(),
            encode(&host.fingerprint)
        );
    }
}

#[cfg(windows)]
pub fn known_directory(roaming: bool) -> Result<PathBuf> {
    use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
    if let Some(value) = std::env::var_os(if roaming { "APPDATA" } else { "LOCALAPPDATA" }) {
        return Ok(value.into());
    }
    unsafe {
        let value = SHGetKnownFolderPath(
            if roaming {
                &FOLDERID_RoamingAppData
            } else {
                &FOLDERID_LocalAppData
            },
            KF_FLAG_DEFAULT,
            None,
        )?;
        let result = value
            .to_string()
            .context("AppData path is not valid Unicode");
        CoTaskMemFree(Some(value.0.cast()));
        Ok(PathBuf::from(result?))
    }
}
