//! Pure address-sheet decisions shared by the UI and tests.
use crate::{hosts::Endpoint, identity};
use anyhow::{Context, Result, ensure};
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Link(String),
    Pair { address: String, code: String },
    Connect(String),
    Invalid(&'static str),
}
pub fn action(address: &str, code: &str) -> Action {
    let address = address.trim();
    if address.is_empty() {
        return Action::Invalid("Enter an address.");
    }
    if address.to_ascii_lowercase().starts_with("sill:") {
        return Action::Link(address.into());
    }
    let code = code.trim();
    if code.is_empty() {
        return Action::Connect(address.into());
    }
    let digits: String = code.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != 12
        || !code
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_whitespace() || c == '-')
    {
        return Action::Invalid(
            "A pairing code has 12 digits. Leave it empty if this device is already paired.",
        );
    }
    Action::Pair {
        address: address.into(),
        code: digits,
    }
}
pub struct PairLink {
    pub pin: [u8; 32],
    pub secret: Vec<u8>,
    pub endpoints: Vec<Endpoint>,
}
fn unescape(s: &str) -> Result<String> {
    let mut bytes = Vec::new();
    let mut input = s.bytes();
    while let Some(b) = input.next() {
        bytes.push(if b == b'%' {
            let h = input.next().context("invalid link escape")?;
            let l = input.next().context("invalid link escape")?;
            u8::from_str_radix(std::str::from_utf8(&[h, l])?, 16)?
        } else {
            b
        });
    }
    Ok(String::from_utf8(bytes)?)
}
impl PairLink {
    pub fn parse(raw: &str) -> Result<Self> {
        let (scheme, query) = raw.trim().split_once('?').context("invalid sill: link")?;
        ensure!(
            scheme.eq_ignore_ascii_case("sill://pair"),
            "expected a sill://pair link"
        );
        let mut fields = std::collections::HashMap::new();
        let mut addresses = Vec::new();
        for field in query.split('&') {
            let (k, v) = field
                .split_once('=')
                .context("invalid pairing link field")?;
            let v = unescape(v)?;
            if k == "a" {
                addresses.push(v);
            } else {
                ensure!(
                    fields.insert(k, v).is_none(),
                    "duplicate pairing link field"
                );
            }
        }
        ensure!(
            fields.get("v").map(String::as_str) == Some("1"),
            "unsupported pairing link version"
        );
        let pin: [u8; 32] = identity::decode(fields.get("k").context("link key missing")?, 32)?
            .try_into()
            .unwrap();
        ensure!(
            fields.get("m") == Some(&identity::mac_id(&pin)),
            "link identity mismatch"
        );
        let secret = identity::decode(fields.get("s").context("link secret missing")?, 16)?;
        let port = fields.get("p").context("link port missing")?.parse()?;
        let endpoints = addresses
            .iter()
            .map(|a| Endpoint::with_port(a, port))
            .collect::<Result<Vec<_>>>()?;
        ensure!(!endpoints.is_empty(), "link has no addresses");
        Ok(Self {
            pin,
            secret,
            endpoints,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_sheet_rules() {
        assert_eq!(action(" ", ""), Action::Invalid("Enter an address."));
        assert_eq!(
            action(" SILL://pair?v=1 ", "bad"),
            Action::Link("SILL://pair?v=1".into())
        );
        assert_eq!(
            action(" my-pc:7455 ", ""),
            Action::Connect("my-pc:7455".into())
        );
        assert_eq!(
            action("my-pc", "123 456-789 012"),
            Action::Pair {
                address: "my-pc".into(),
                code: "123456789012".into()
            }
        );
        for bad in [
            "123",
            "12345678901x",
            "１２３４５６７８９０１２",
            "1234567890123",
        ] {
            assert!(matches!(action("my-pc", bad), Action::Invalid(_)));
        }
    }
    #[test]
    fn pinned_link_round_trip_and_invalid_fields() {
        let pin = [1; 32];
        let pair = sill_core::pairing::PairingWindow::new(&pin);
        let raw = pair.link(&pin, "Work Mac", &["2001:db8::1".into(), "host".into()]);
        let parsed = PairLink::parse(&raw).unwrap();
        assert_eq!(parsed.pin, pin);
        assert_eq!(parsed.endpoints[0].host, "2001:db8::1");
        assert!(PairLink::parse(&format!("{raw}&k=bad")).is_err());
        assert!(PairLink::parse(&raw.replace("v=1", "v=2")).is_err());
        assert!(PairLink::parse(&raw.replace("m=", "m=wrong")).is_err());
    }
}

/// Lookup completion is independent of modal UI state; stale replies cannot clear
/// a newer request's busy flag.
#[derive(Default)]
pub struct Lookup {
    serial: u64,
    pending: bool,
}
impl Lookup {
    pub fn begin(&mut self) -> u64 {
        self.serial += 1;
        self.pending = true;
        self.serial
    }
    pub fn pending(&self) -> bool {
        self.pending
    }
    pub fn complete(&mut self, id: u64) -> bool {
        if !self.pending || id != self.serial {
            return false;
        }
        self.pending = false;
        true
    }
}
#[cfg(test)]
mod lookup_tests {
    #[test]
    fn completion_releases_busy_and_ignores_stale_results() {
        let mut lookup = super::Lookup::default();
        let old = lookup.begin();
        let current = lookup.begin();
        assert!(!lookup.complete(old));
        assert!(lookup.pending());
        // A dialog being open does not prevent completion from clearing busy.
        assert!(lookup.complete(current));
        assert!(!lookup.pending());
        assert!(!lookup.complete(current));
        let next = lookup.begin();
        assert!(lookup.complete(next));
    }
}
