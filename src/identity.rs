use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use p256::{PublicKey, pkcs8::DecodePublicKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
use x509_parser::prelude::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub fingerprint: String,
    pub name: String,
    pub model: Option<String>,
    pub paired_at: f64,
}
#[derive(Serialize, Deserialize)]
struct Stored {
    private_key: String,
    certificate: String,
    recognition_key: String,
}
pub struct Identity {
    pub private_key: Vec<u8>,
    pub certificate: Vec<u8>,
    pub recognition_key: [u8; 32],
    pub fingerprint: [u8; 32],
    pub devices: Vec<Device>,
    pub directory: PathBuf,
}
pub fn decode(s: &str, length: usize) -> Result<Vec<u8>> {
    let v = B64.decode(s)?;
    ensure!(
        v.len() == length && B64.encode(&v) == s,
        "non-canonical base64url or wrong length"
    );
    Ok(v)
}
pub fn encode(bytes: &[u8]) -> String {
    B64.encode(bytes)
}
pub fn public_key(certificate: &[u8]) -> Result<Vec<u8>> {
    let (remaining, cert) =
        X509Certificate::from_der(certificate).map_err(|e| anyhow::anyhow!("certificate: {e}"))?;
    ensure!(remaining.is_empty(), "trailing certificate bytes");
    let spki = cert.public_key().raw;
    ensure!(spki.len() == 91, "expected 91-byte P-256 SPKI");
    PublicKey::from_public_key_der(spki).context("client key must be P-256")?;
    Ok(spki.to_vec())
}
pub fn fingerprint(certificate: &[u8]) -> Result<[u8; 32]> {
    Ok(Sha256::digest(public_key(certificate)?).into())
}
pub fn mac_id(fingerprint: &[u8; 32]) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut result = String::with_capacity(16);
    let mut acc = 0u32;
    let mut bits = 0;
    for b in &fingerprint[..10] {
        acc = (acc << 8) | u32::from(*b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            result.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    result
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
impl Identity {
    pub fn load(directory: &Path) -> Result<Self> {
        fs::create_dir_all(directory)?;
        let path = directory.join("identity.dat");
        let stored: Stored = if path.exists() {
            serde_json::from_slice(&unseal(&fs::read(&path)?)?)
                .context("identity is unreadable; refusing to replace it")?
        } else {
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
            let mut params = rcgen::CertificateParams::new(vec!["sill".into()])?;
            params.not_before = rcgen::date_time_ymd(2026, 1, 1);
            params.not_after = rcgen::date_time_ymd(2100, 1, 1);
            params.distinguished_name = rcgen::DistinguishedName::new();
            let mut serial = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut serial);
            serial[0] &= 0x7f;
            serial[15] |= 1;
            params.serial_number = Some(serial.to_vec().into());
            params.distinguished_name.push(
                rcgen::DnType::CommonName,
                serial[..8]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
            );
            let cert = params.self_signed(&key)?;
            let mut recognition = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut recognition);
            let stored = Stored {
                private_key: encode(&key.serialize_der()),
                certificate: encode(cert.der()),
                recognition_key: encode(&recognition),
            };
            atomic_write(&path, &seal(&serde_json::to_vec(&stored)?)?)?;
            stored
        };
        let certificate = B64.decode(&stored.certificate)?;
        let private_key = B64.decode(&stored.private_key)?;
        let recognition_key = decode(&stored.recognition_key, 32)?.try_into().unwrap();
        let fingerprint = fingerprint(&certificate)?;
        let devices = Self::read_devices(directory)?;
        Ok(Self {
            private_key,
            certificate,
            recognition_key,
            fingerprint,
            devices,
            directory: directory.to_owned(),
        })
    }
    pub fn read_devices(directory: &Path) -> Result<Vec<Device>> {
        let path = directory.join("devices.json");
        if !path.exists() {
            return Ok(vec![]);
        }
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }
    pub fn save_devices(&self) -> Result<()> {
        atomic_write(
            &self.directory.join("devices.json"),
            &serde_json::to_vec_pretty(&self.devices)?,
        )
    }
    pub fn paired(&self, fp: &[u8; 32]) -> bool {
        self.devices.iter().any(|d| d.fingerprint == encode(fp))
    }
    pub fn add_device(&mut self, fp: &[u8; 32], name: String, model: Option<String>) -> Result<()> {
        let previous = self.devices.clone();
        self.devices.retain(|d| d.fingerprint != encode(fp));
        self.devices.push(Device {
            fingerprint: encode(fp),
            name,
            model,
            paired_at: crate::wire::now(),
        });
        if let Err(e) = self.save_devices() {
            self.devices = previous;
            return Err(e);
        }
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mac_id_vectors() {
        assert_eq!(
            mac_id(&Sha256::digest(b"example").into()),
            "A3C5HR4RBV67YR21"
        );
        assert_eq!(mac_id(&[0; 32]), "0000000000000000");
        assert_eq!(mac_id(&[255; 32]), "ZZZZZZZZZZZZZZZZ");
    }
    #[test]
    fn persistent_identity_and_devices() {
        let dir = tempfile::tempdir().unwrap();
        let mut id = Identity::load(dir.path()).unwrap();
        let fp = id.fingerprint;
        assert_eq!(fp, fingerprint(&id.certificate).unwrap());
        id.add_device(&[2; 32], "Tablet".into(), Some("model".into()))
            .unwrap();
        let other = Identity::load(dir.path()).unwrap();
        assert_eq!(fp, other.fingerprint);
        assert_eq!(id.private_key, other.private_key);
        assert_eq!(id.recognition_key, other.recognition_key);
        assert!(other.paired(&[2; 32]));
    }
    #[test]
    fn canonical_base64() {
        assert!(decode("ERERERERERERERERERERERERERERERERERERERERERE", 32).is_ok());
        assert!(decode("ERERERERERERERERERERERERERERERERERERERERERE=", 32).is_err());
        assert!(decode("ERERERERERERERERERERERERERERERERERERERERERF", 32).is_err());
    }
}
