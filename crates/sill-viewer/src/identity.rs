#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
pub use sill_core::identity::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn load(directory: &Path) -> Result<Identity> {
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
        Ok(PathBuf::from(std::env::var("APPDATA").context("APPDATA missing")?).join("SillViewer"))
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
    }
}
