pub fn address_literal(address: &str) -> String {
    if address.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{address}]")
    } else {
        address.into()
    }
}
use crate::{
    identity::{self, Identity},
    payloads::{PairRequest, PairResult},
};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::{Rng, RngCore};
use sha2::Sha256;
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};
use unicode_general_category::{GeneralCategory as G, get_general_category};

type H = Hmac<Sha256>;
const TABLE: [[usize; 10]; 10] = [
    [0, 3, 1, 7, 5, 9, 8, 6, 4, 2],
    [7, 0, 9, 2, 1, 5, 4, 8, 6, 3],
    [4, 2, 0, 6, 8, 7, 1, 3, 5, 9],
    [1, 7, 5, 0, 9, 8, 3, 4, 2, 6],
    [6, 1, 2, 3, 0, 4, 5, 9, 7, 8],
    [3, 6, 7, 4, 2, 0, 9, 5, 8, 1],
    [5, 8, 6, 9, 7, 2, 0, 1, 3, 4],
    [8, 9, 4, 5, 3, 6, 2, 0, 1, 7],
    [9, 4, 3, 8, 6, 1, 7, 2, 0, 5],
    [2, 5, 8, 1, 4, 3, 6, 7, 9, 0],
];
fn check(digits: &[u8]) -> usize {
    digits.iter().fold(0, |n, d| TABLE[n][(d - b'0') as usize])
}
pub fn normalize(code: &str) -> Option<String> {
    let code: String = code
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '\u{a0}'))
        .collect();
    (code.len() == 12 && code.bytes().all(|b| b.is_ascii_digit()) && check(code.as_bytes()) == 0)
        .then_some(code)
}
pub fn generate_code() -> String {
    let mut digits: Vec<u8> = (0..11)
        .map(|_| b'0' + rand::thread_rng().gen_range(0..10))
        .collect();
    digits.push(b'0' + check(&digits) as u8);
    String::from_utf8(digits).unwrap()
}
pub fn code_key(code: &str, host: &[u8; 32]) -> [u8; 32] {
    let mut salt = b"sill-pair-v1".to_vec();
    salt.extend_from_slice(host);
    let mut key = [0; 32];
    pbkdf2_hmac::<Sha256>(code.as_bytes(), &salt, 600_000, &mut key);
    key
}
pub fn proof(key: &[u8], host: &[u8; 32], device: &[u8; 32], is_device: bool) -> [u8; 32] {
    let mut mac = H::new_from_slice(key).unwrap();
    mac.update(if is_device {
        b"sill-pair-v1 device\0"
    } else {
        b"sill-pair-v1 mac\0"
    });
    mac.update(if is_device { device } else { host });
    mac.update(if is_device { host } else { device });
    mac.finalize().into_bytes().into()
}
pub fn recognition_tag(key: &[u8; 32], nonce: &[u8; 6]) -> String {
    let mut mac = H::new_from_slice(key).unwrap();
    mac.update(b"sill-tag-v1");
    mac.update(nonce);
    let mut tag = nonce.to_vec();
    tag.extend_from_slice(&mac.finalize().into_bytes()[..6]);
    identity::encode(&tag)
}
pub fn safe_text(s: &str, limit: usize) -> String {
    let mut result = String::new();
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = !result.is_empty();
            continue;
        }
        if matches!(
            get_general_category(c),
            G::Control | G::Format | G::Surrogate | G::PrivateUse | G::Unassigned
        ) {
            continue;
        }
        if space {
            result.push(' ');
            space = false;
        }
        result.push(c);
    }
    result.chars().take(limit).collect::<String>().trim().into()
}
fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~:".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
pub struct PairingWindow {
    pub code: String,
    key: [u8; 32],
    secret: [u8; 16],
    opened: Instant,
    failures: u8,
    used: bool,
    retry_at: Instant,
    sources: HashMap<IpAddr, Instant>,
}
impl PairingWindow {
    pub fn new(host: &[u8; 32]) -> Self {
        let code = generate_code();
        let key = code_key(&code, host);
        let mut secret = [0; 16];
        rand::thread_rng().fill_bytes(&mut secret);
        let opened = Instant::now();
        Self {
            code,
            key,
            secret,
            opened,
            failures: 0,
            used: false,
            retry_at: opened,
            sources: HashMap::new(),
        }
    }
    pub fn link(&self, fp: &[u8; 32], name: &str, addresses: &[String]) -> String {
        let mut link = format!(
            "sill://pair?v=1&m={}&k={}&s={}&n={}&p=7455",
            identity::mac_id(fp),
            identity::encode(fp),
            identity::encode(&self.secret),
            percent(name)
        );
        for address in addresses {
            link.push_str("&a=");
            link.push_str(&percent(&address_literal(address)));
        }
        link
    }
    pub fn exchange(
        &mut self,
        r: &PairRequest,
        device: &[u8; 32],
        host: &Identity,
        name: &str,
        source: IpAddr,
    ) -> PairResult {
        self.exchange_at(r, device, host, name, source, Instant::now())
    }
    fn exchange_at(
        &mut self,
        r: &PairRequest,
        device: &[u8; 32],
        host: &Identity,
        name: &str,
        source: IpAddr,
        now: Instant,
    ) -> PairResult {
        if r.v != 1 || !matches!(r.method.as_str(), "code" | "qr") || self.used {
            return PairResult::failure("closed");
        }
        if now.duration_since(self.opened) >= Duration::from_secs(300) {
            return PairResult::failure("expired");
        }
        let retry = self.sources.get(&source).map_or(self.retry_at, |last| {
            self.retry_at.max(*last + Duration::from_secs(5))
        });
        if now < retry {
            let mut result = PairResult::failure("busy");
            result.retry_after = Some((retry - now).as_secs_f64());
            return result;
        }
        self.sources.insert(source, now);
        let key: &[u8] = if r.method == "code" {
            &self.key
        } else {
            &self.secret
        };
        let expected = proof(key, &host.fingerprint, device, true);
        use subtle::ConstantTimeEq;
        let valid =
            identity::decode(&r.proof, 32).is_ok_and(|p| bool::from(expected.ct_eq(p.as_slice())));
        if !valid {
            self.failures += 1;
            if self.failures >= 5 {
                self.used = true;
                return PairResult::failure("stopped");
            }
            self.retry_at = now + Duration::from_secs(1 << (self.failures - 1));
            let mut result = PairResult::failure("code");
            result.tries_left = Some(5 - self.failures);
            return result;
        }
        let result = PairResult {
            ok: true,
            proof: Some(identity::encode(&proof(
                key,
                &host.fingerprint,
                device,
                false,
            ))),
            mac_id: Some(identity::mac_id(&host.fingerprint)),
            name: Some(name.into()),
            recognition_key: Some(identity::encode(&host.recognition_key)),
            ..Default::default()
        };
        self.used = true;
        result
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;
    #[test]
    fn damm_vectors_and_mutations() {
        assert_eq!(normalize("4829 1355-7208").as_deref(), Some("482913557208"));
        for s in ["482913557209", "482913557280", "٤82913557208", ""] {
            assert!(normalize(s).is_none());
        }
        for _ in 0..100 {
            let s = generate_code();
            assert!(normalize(&s).is_some());
            for i in 0..12 {
                let mut v = s.as_bytes().to_vec();
                v[i] = b'0' + (v[i] - b'0' + 1) % 10;
                assert!(normalize(std::str::from_utf8(&v).unwrap()).is_none());
            }
        }
    }
    #[test]
    fn proof_vectors() {
        let host = Sha256::digest(b"mac").into();
        let dev = Sha256::digest(b"device").into();
        let k = code_key("482913557208", &host);
        assert_eq!(
            k.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "e9baf879a1cc4ac8b21554df480b6c1621671319107c91e7cb05d154f649d31d"
        );
        assert_eq!(
            identity::encode(&proof(&k, &host, &dev, true)),
            "dk7PZj4vHsAxj--1u9Vg7ehSn8a1tWc0RCG46YpFVO8"
        );
        assert_eq!(
            identity::encode(&proof(&k, &host, &dev, false)),
            "6BmGWC9XT8J8OY8phhq9bASgoSnoWpRxBeqZtvRrWmk"
        );
        assert_eq!(
            identity::encode(&proof(&[0x22; 16], &host, &dev, true)),
            "AyZAJqNTU5nSKEaHx6RZOf0K5dOeygR_8JSrCV_gNOo"
        );
        assert_eq!(
            identity::encode(&proof(&[0x22; 16], &host, &dev, false)),
            "XAX-uZPsq_Ax8fvI_sV7Ex0a-ROi19rI-FW-ykPh9TE"
        );
    }
    #[test]
    fn recognition_vector() {
        assert_eq!(
            recognition_tag(&[0x11; 32], &[0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6]),
            "oaKjpKWmL4V47Ctm"
        );
    }
    #[test]
    fn safe_names() {
        assert_eq!(safe_text("  a\n\t b\u{202e}c\u{e000}  ", 64), "a bc");
        assert_eq!(safe_text("😀é中", 2), "😀é");
    }
    #[test]
    fn pairing_limits_and_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let host = Identity::load(dir.path()).unwrap();
        let mut w = PairingWindow::new(&host.fingerprint);
        let now = w.opened;
        let ip = "100.1.2.3".parse().unwrap();
        let dev = [3; 32];
        let mut r = PairRequest {
            v: 2,
            method: "code".into(),
            proof: "bad".into(),
            name: "tab".into(),
            model: None,
        };
        assert_eq!(
            w.exchange_at(&r, &dev, &host, "my-pc", ip, now)
                .reason
                .as_deref(),
            Some("closed")
        );
        r.v = 1;
        for i in 0..5 {
            let t = now + Duration::from_secs(i * 10);
            let answer = w.exchange_at(&r, &dev, &host, "my-pc", ip, t);
            assert_eq!(
                answer.reason.as_deref(),
                Some(if i == 4 { "stopped" } else { "code" })
            );
            if i < 4 {
                assert_eq!(
                    w.exchange_at(&r, &dev, &host, "my-pc", ip, t)
                        .reason
                        .as_deref(),
                    Some("busy")
                );
            }
        }
        assert_eq!(
            w.exchange_at(&r, &dev, &host, "my-pc", ip, now + Duration::from_secs(60))
                .reason
                .as_deref(),
            Some("closed")
        );
        let mut w = PairingWindow::new(&host.fingerprint);
        r.method = "qr".into();
        r.proof = identity::encode(&proof(&w.secret, &host.fingerprint, &dev, true));
        assert!(w.exchange(&r, &dev, &host, "my-pc", ip).ok);
        assert!(!w.exchange(&r, &dev, &host, "my-pc", ip).ok);
        assert!(
            w.link(
                &host.fingerprint,
                "my-pc +",
                "100.101.102.103"
                    .to_string()
                    .as_str()
                    .split(',')
                    .map(str::to_string)
                    .collect::<Vec<_>>()
                    .as_slice()
            )
            .contains("n=my-pc%20%2B&p=7455&a=100.101.102.103")
        );
        let mut w = PairingWindow::new(&host.fingerprint);
        assert_eq!(
            w.exchange_at(
                &r,
                &dev,
                &host,
                "my-pc",
                ip,
                w.opened + Duration::from_secs(300)
            )
            .reason
            .as_deref(),
            Some("expired")
        );
    }
}
