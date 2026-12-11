use crate::keymap::{HostOs, KeyMode};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sill_core::{
    host_info::{HostInfo, SignedHostInfo},
    identity::{decode, mac_id},
    pairing::safe_text,
};
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}
impl Endpoint {
    pub fn parse(raw: &str) -> Result<Self> {
        Self::with_port(raw, 7455)
    }
    pub fn with_port(raw: &str, default: u16) -> Result<Self> {
        let t = raw.trim();
        ensure!(
            !t.is_empty()
                && !t.starts_with("sill://")
                && !t.contains('/')
                && !t.chars().any(char::is_whitespace),
            "invalid endpoint"
        );
        let (host, port) = if let Some(t) = t.strip_prefix('[') {
            let (host, rest) = t.split_once(']').context("unclosed IPv6 bracket")?;
            let port = if rest.is_empty() {
                default
            } else {
                rest.strip_prefix(':')
                    .context("invalid IPv6 suffix")?
                    .parse()?
            };
            (host, port)
        } else if t.matches(':').count() == 1 {
            let (h, p) = t.split_once(':').unwrap();
            (h, p.parse()?)
        } else {
            (t, default)
        };
        ensure!(
            !host.is_empty() && port != 0 && !host.contains(['[', ']']),
            "invalid host or port"
        );
        Ok(Self {
            host: host.into(),
            port,
        })
    }
}
impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}
pub fn keepable(host: &str, loopback: bool) -> bool {
    let h = host.to_lowercase();
    if h.is_empty() || h.contains('%') {
        return false;
    }
    if matches!(h.as_str(), "localhost" | "localhost.") {
        return loopback;
    }
    match h.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => !ip.is_link_local() && (loopback || !ip.is_loopback()),
        Ok(IpAddr::V6(ip)) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                keepable(&v4.to_string(), loopback)
            } else {
                !ip.is_unicast_link_local() && (loopback || !ip.is_loopback())
            }
        }
        Err(_) => true,
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedHost {
    /// Canonical base64url SHA-256 SPKI, the full identity (not just its display prefix).
    pub id: String,
    pub name: String,
    pub addresses: Vec<Endpoint>,
    pub port: u16,
    #[serde(default)]
    pub os: HostOs,
    /// Display-only OS hint; key translation continues to use HostOs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default)]
    pub key_mode: KeyMode,
    pub recognition_key: Option<String>,
    #[serde(default)]
    pub info_issued_at: f64,
    #[serde(default)]
    pub last_connected: Option<f64>,
    #[serde(default)]
    pub last_worked: Option<Endpoint>,
    /// Live Bonjour routes are session hints, never durable address history.
    #[serde(skip)]
    pub discovered: Vec<Endpoint>,
}
impl SavedHost {
    /// Older caches have only HostOs. Its Mac default must not label an unknown discovery result.
    pub fn platform_hint(&self) -> Option<&str> {
        self.platform.as_deref().or(match self.os {
            HostOs::Windows => Some("windows"),
            HostOs::Mac if self.last_connected.is_some() || self.info_issued_at > 0. => {
                Some("macos")
            }
            _ => None,
        })
    }

    fn validate(&self) -> Result<()> {
        self.pin()?;
        ensure!(self.port != 0, "invalid saved host port");
        for e in self.addresses.iter().chain(&self.last_worked) {
            ensure!(
                Endpoint::parse(&e.to_string())? == *e,
                "invalid saved endpoint"
            );
        }
        Ok(())
    }
    pub fn pin(&self) -> Result<[u8; 32]> {
        Ok(decode(&self.id, 32)?.try_into().unwrap())
    }
    pub fn endpoints(&self) -> Vec<Endpoint> {
        let mut out = Vec::new();
        for e in self
            .last_worked
            .iter()
            .chain(&self.discovered)
            .chain(&self.addresses)
        {
            if !out.contains(e) {
                out.push(e.clone());
            }
        }
        out
    }
    /// Authenticate the exact signed bytes, key pin and macID before accepting ANY field.
    pub fn apply_info(&mut self, payload: &[u8]) -> Result<bool> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use p256::{
            ecdsa::{Signature, VerifyingKey, signature::Verifier},
            pkcs8::EncodePublicKey,
        };
        use sha2::{Digest, Sha256};
        use subtle::ConstantTimeEq;
        let envelope: SignedHostInfo = serde_json::from_slice(payload)?;
        let info = STANDARD.decode(envelope.info)?;
        let point = STANDARD.decode(envelope.key)?;
        ensure!(point.len() == 65 && point[0] == 4, "invalid host point");
        let key = VerifyingKey::from_sec1_bytes(&point)?;
        key.verify(
            &info,
            &Signature::from_der(&STANDARD.decode(envelope.sig)?)?,
        )?;
        let fp: [u8; 32] = Sha256::digest(key.to_public_key_der()?.as_bytes()).into();
        ensure!(
            bool::from(fp.ct_eq(&self.pin()?)),
            "signed info pin mismatch"
        );
        let info: HostInfo = serde_json::from_slice(&info)?;
        ensure!(info.mac_id == mac_id(&fp), "signed info macID mismatch");
        if !info.issued_at.is_finite() || info.issued_at <= self.info_issued_at {
            return Ok(false);
        }
        let name = safe_text(&info.name, 64);
        if !name.is_empty() {
            self.name = name;
        }
        if info.remote_port != 0 {
            self.port = info.remote_port;
        }
        self.os = HostOs::from_wire(info.os.as_deref());
        self.platform = info.os;
        let usable: Vec<_> = info
            .addresses
            .into_iter()
            .filter(|a| keepable(&a.host, false))
            .filter_map(|a| {
                let e = Endpoint::with_port(&a.host, a.port.unwrap_or(self.port)).ok()?;
                // Address host and port are separate wire fields; reject embedded ports.
                (e.host == a.host && e.port == a.port.unwrap_or(self.port)).then_some(e)
            })
            .collect();
        // Keep the typed route as a fallback, as Android keeps typedAddresses separately.
        if info.remote_access && !usable.is_empty() {
            let old = std::mem::replace(&mut self.addresses, usable);
            for a in old {
                if !self.addresses.contains(&a) {
                    self.addresses.push(a);
                }
            }
        }
        self.info_issued_at = info.issued_at;
        Ok(true)
    }
}
pub struct HostStore {
    path: PathBuf,
}
impl HostStore {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join("hosts.json"),
        }
    }
    fn lock(&self) -> Result<std::fs::File> {
        std::fs::create_dir_all(self.path.parent().unwrap())?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("lock"))?;
        file.lock()?;
        Ok(file)
    }
    pub fn load(&self) -> Result<Vec<SavedHost>> {
        if !self.path.exists() {
            return Ok(vec![]);
        }
        let hosts: Vec<SavedHost> = serde_json::from_slice(&std::fs::read(&self.path)?)?;
        for h in &hosts {
            h.validate()?;
        }
        Ok(hosts)
    }
    pub fn upsert(&self, host: SavedHost) -> Result<()> {
        host.validate()?;
        let _lock = self.lock()?;
        let mut hosts = self.load()?;
        hosts.retain(|h| h.id != host.id);
        hosts.insert(0, host);
        std::fs::create_dir_all(self.path.parent().unwrap())?;
        crate::identity::atomic_write(&self.path, &serde_json::to_vec_pretty(&hosts)?)
    }
    pub fn remove(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut hosts = self.load()?;
        hosts.retain(|h| h.id != id);
        crate::identity::atomic_write(&self.path, &serde_json::to_vec_pretty(&hosts)?)
    }
    pub fn resolve(&self, name: &str) -> Result<SavedHost> {
        self.resolve_discovered(name, &[])
    }
    /// Discovery supplies routes only. The saved identity still pins every TLS attempt.
    pub fn resolve_discovered(
        &self,
        name: &str,
        found: &[crate::discovery::Found],
    ) -> Result<SavedHost> {
        resolve_saved(&self.load()?, name, found)
    }
}
/// Resolve a cached host snapshot without filesystem work on the UI thread.
pub fn resolve_saved(
    saved: &[SavedHost],
    name: &str,
    found: &[crate::discovery::Found],
) -> Result<SavedHost> {
    let rows = crate::discovery::merge(saved, found, None, &[], true);
    let ep = Endpoint::parse(name).ok();
    let matches: Vec<_> = saved
        .iter()
        .cloned()
        .map(|mut h| {
            if let Some(row) = rows.iter().find(|r| r.id.as_deref() == Some(&h.id)) {
                h.discovered = row.addresses.clone();
            }
            // A restarted host may advertise a new port without a recognition tag.
            // Accept the typed route only when it is live and its IP was saved.
            if let Some(e) = &ep
                && e.host.parse::<IpAddr>().is_ok()
                && h.endpoints().iter().any(|a| a.host == e.host)
                && found.iter().any(|f| f.addresses.contains(e))
            {
                h.discovered.retain(|a| a != e);
                h.discovered.insert(0, e.clone());
            }
            h
        })
        .filter(|h| {
            h.name.eq_ignore_ascii_case(name)
                || (!name.is_empty() && h.id.starts_with(name))
                || ep.as_ref().is_some_and(|e| h.endpoints().contains(e))
        })
        .collect();
    ensure!(
        matches.len() == 1,
        "host must match exactly one paired host (found {}); pair it first or use its unique id prefix, full name or live address",
        matches.len()
    );
    Ok(matches.into_iter().next().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoint_vectors() {
        for (s, h, p) in [
            ("my-pc", "my-pc", 7455),
            ("host:42", "host", 42),
            ("[::1]:42", "::1", 42),
            ("::1", "::1", 7455),
            ("[::1]", "::1", 7455),
        ] {
            let e = Endpoint::parse(s).unwrap();
            assert_eq!((&*e.host, e.port), (h, p));
            assert_eq!(Endpoint::parse(&e.to_string()).unwrap(), e);
        }
        for s in [
            "",
            "a:0",
            "a:65536",
            "a:b",
            "sill://a",
            "a b",
            "a/b",
            "[::1",
            "[::1]oops",
        ] {
            assert!(Endpoint::parse(s).is_err(), "{s}");
        }
    }
    #[test]
    fn saved_address_filter() {
        for h in [
            "169.254.2.3",
            "fe80::2",
            "febf::2",
            "::ffff:169.254.2.3",
            "x%en0",
        ] {
            assert!(!keepable(h, true));
        }
        for h in ["127.0.0.2", "::1", "localhost.", "::ffff:127.0.0.1"] {
            assert!(!keepable(h, false));
            assert!(keepable(h, true));
        }
        assert!(keepable("fearless.ts.net", false));
    }
    #[test]
    fn atomic_host_replacement_and_corruption() {
        let d = tempfile::tempdir().unwrap();
        let store = HostStore::new(d.path());
        let mut h = SavedHost {
            id: sill_core::identity::encode(&[1; 32]),
            name: "a".into(),
            addresses: vec![Endpoint::parse("my-pc").unwrap()],
            port: 7455,
            os: HostOs::Mac,
            platform: None,
            key_mode: KeyMode::MacShortcuts,
            recognition_key: None,
            info_issued_at: 0.,
            last_connected: None,
            last_worked: None,
            discovered: vec![],
        };
        store.upsert(h.clone()).unwrap();
        assert_eq!(store.resolve(&h.id[..8]).unwrap().id, h.id);
        assert!(store.resolve("").is_err());
        let mut collision = h.clone();
        collision.id =
            sill_core::identity::encode(&[1; 31].into_iter().chain([2]).collect::<Vec<_>>());
        store.upsert(collision.clone()).unwrap();
        assert!(store.resolve(&h.id[..8]).is_err());
        store.remove(&collision.id).unwrap();
        let live = crate::discovery::Found {
            name: "renamed".into(),
            addresses: vec![Endpoint::parse("192.168.1.2:63216").unwrap()],
            door: crate::discovery::Door::PairingRequired,
            tag: None,
            os: None,
            hostname: None,
        };
        h.addresses
            .push(Endpoint::parse("192.168.1.2:63212").unwrap());
        store.upsert(h.clone()).unwrap();
        assert!(store.resolve("192.168.1.2:63216").is_err());
        let refreshed = store
            .resolve_discovered("192.168.1.2:63216", &[live])
            .unwrap();
        assert_eq!(refreshed.pin().unwrap(), h.pin().unwrap());
        assert_eq!(refreshed.discovered[0].port, 63216);
        store.upsert(refreshed).unwrap();
        assert!(
            !store.load().unwrap()[0]
                .addresses
                .iter()
                .any(|e| e.port == 63216)
        );
        h.last_worked = Some(Endpoint::parse("192.168.1.2:63217").unwrap());
        store.upsert(h.clone()).unwrap();
        assert_eq!(store.resolve("192.168.1.2:63217").unwrap().id, h.id);
        let mut invalid = h.clone();
        invalid.addresses[0].port = 0;
        assert!(store.upsert(invalid).is_err());
        let mut invalid = h.clone();
        invalid.addresses[0].host = "bad/host".into();
        assert!(store.upsert(invalid).is_err());
        let mut workers = vec![];
        for n in 10..26 {
            let directory = d.path().to_owned();
            let mut h = h.clone();
            h.id = sill_core::identity::encode(&[n; 32]);
            workers.push(std::thread::spawn(move || {
                HostStore::new(&directory).upsert(h).unwrap()
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
        assert_eq!(store.load().unwrap().len(), 17);
        for h in store.load().unwrap().into_iter().filter(|v| v.id != h.id) {
            store.remove(&h.id).unwrap();
        }
        h.name = "b".into();
        store.upsert(h).unwrap();
        assert_eq!(store.load().unwrap().len(), 1);
        assert_eq!(store.load().unwrap()[0].name, "b");
        store.remove(&store.load().unwrap()[0].id).unwrap();
        assert!(store.load().unwrap().is_empty());
        std::fs::write(d.path().join("hosts.json"), b"bad").unwrap();
        assert!(store.load().is_err());
    }
}

#[cfg(test)]
mod signed_tests {
    use super::*;
    #[test]
    fn signed_info_exact_bytes_pin_macid_replay_and_tamper() {
        let d = tempfile::tempdir().unwrap();
        let id = sill_core::identity::Identity::load(d.path()).unwrap();
        let mut saved = SavedHost {
            id: sill_core::identity::encode(&id.fingerprint),
            name: "before".into(),
            addresses: vec![Endpoint::parse("typed").unwrap()],
            port: 7455,
            os: HostOs::Mac,
            platform: None,
            key_mode: KeyMode::Exact,
            recognition_key: None,
            info_issued_at: 0.,
            last_connected: None,
            last_worked: None,
            discovered: vec![],
        };
        // Deliberately noncanonical whitespace/key order. Never verify reserialized JSON.
        let bytes = format!(
            r#"{{ "os":"windows", "name":"after", "macID":"{}", "issuedAt":42, "v":1, "remoteAccess":true,"remotePort":8000,"internet":false,"addresses":[{{"host":"::1","kind":"lan","via":"x"}},{{"host":"bad/host","port":8000,"kind":"lan","via":"x"}},{{"host":"zero","port":0,"kind":"lan","via":"x"}},{{"host":"host.ts.net","kind":"vpn","via":"Tailscale"}}] }}"#,
            mac_id(&id.fingerprint)
        );
        let signed = sill_core::host_info::sign(&id.private_key, bytes.as_bytes()).unwrap();
        let payload = serde_json::to_vec(&signed).unwrap();
        assert!(saved.apply_info(&payload).unwrap());
        assert_eq!(saved.os, HostOs::Windows);
        assert_eq!(saved.platform_hint(), Some("windows"));
        assert_eq!(saved.name, "after");
        assert_eq!(saved.key_mode, KeyMode::Exact);
        assert_eq!(saved.addresses[0].host, "host.ts.net");
        assert!(
            !saved
                .addresses
                .iter()
                .any(|a| matches!(a.host.as_str(), "::1" | "zero" | "bad/host"))
        );
        saved.validate().unwrap();
        assert!(!saved.apply_info(&payload).unwrap());
        let mut altered: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        altered["sig"] = serde_json::json!("AAAA");
        assert!(
            saved
                .apply_info(&serde_json::to_vec(&altered).unwrap())
                .is_err()
        );
        saved.id = sill_core::identity::encode(&[9; 32]);
        assert!(saved.apply_info(&payload).is_err());
    }
}
