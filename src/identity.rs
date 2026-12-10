#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
pub use sill_core::identity::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn load(directory: &Path) -> Result<Identity> {
    let identity = Identity::load_with_storage(
        directory,
        Storage {
            seal,
            unseal,
            atomic_write,
        },
    )?;
    // Public discovery hint; the viewer never opens this host's sealed secrets.
    atomic_write(
        &directory.join("host-id.txt"),
        encode(&identity.fingerprint).as_bytes(),
    )?;
    Ok(identity)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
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
        Ok(
            PathBuf::from(std::env::var("LOCALAPPDATA").context("LOCALAPPDATA missing")?)
                .join("SillWindows"),
        )
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!(
            "The host runs on Windows; identity storage on other platforms is for tests only"
        )
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    #[test]
    fn host_storage_preserves_identity_and_atomically_replaces_devices() {
        let directory = tempfile::tempdir().unwrap();
        let mut id = load(directory.path()).unwrap();
        let fingerprint = id.fingerprint;
        id.add_device(&[2; 32], "first".into(), None).unwrap();
        id.add_device(&[3; 32], "second".into(), None).unwrap();
        let loaded = load(directory.path()).unwrap();
        assert_eq!(loaded.fingerprint, fingerprint);
        assert_eq!(loaded.private_key, id.private_key);
        assert!(loaded.paired(&[2; 32]) && loaded.paired(&[3; 32]));
        let path = directory.path().join("identity.dat");
        #[cfg(windows)]
        assert!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).is_err(),
            "Windows host identity must remain DPAPI sealed"
        );
        let stored: serde_json::Value =
            serde_json::from_slice(&read_secret(&path).unwrap()).unwrap();
        assert!(stored["private_key"].is_string());
        fs::write(&path, b"corrupt identity").unwrap();
        assert!(load(directory.path()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"corrupt identity");
    }
}
