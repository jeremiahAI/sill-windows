use crate::hosts::{Endpoint, SavedHost};
use crate::keymap::HostOs;
use anyhow::Result;
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Door {
    Plain,
    Open,
    PairingRequired,
}
pub fn door(p: Option<&str>) -> Door {
    match p {
        None => Door::Plain,
        Some("0") => Door::Open,
        _ => Door::PairingRequired,
    }
}
pub fn recognizes(tag: &str, key: &str) -> bool {
    let Ok(tag_bytes) = sill_core::identity::decode(tag, 12) else {
        return false;
    };
    let Ok(key) = sill_core::identity::decode(key, 32) else {
        return false;
    };
    let expected = sill_core::pairing::recognition_tag(
        &key.try_into().unwrap(),
        &tag_bytes[..6].try_into().unwrap(),
    );
    use subtle::ConstantTimeEq;
    bool::from(expected.as_bytes().ct_eq(tag.as_bytes()))
}
#[derive(Clone, Debug)]
pub struct Found {
    pub name: String,
    pub addresses: Vec<Endpoint>,
    pub door: Door,
    pub tag: Option<String>,
    pub hostname: Option<String>,
    /// The host's `os` TXT key ("macos", "windows"); None from older hosts.
    pub os: Option<String>,
}
#[derive(Debug)]
pub struct Row {
    pub id: Option<String>,
    pub name: String,
    pub os: HostOs,
    pub addresses: Vec<Endpoint>,
    pub door: Door,
    pub nearby: bool,
}
pub fn dev_self(flag: bool) -> bool {
    flag || std::env::var("SILL_VIEWER_DEV").as_deref() == Ok("1")
}
pub fn merge(
    saved: &[SavedHost],
    found: &[Found],
    manual: Option<Endpoint>,
    local: &[IpAddr],
    show_self: bool,
) -> Vec<Row> {
    let own = if show_self {
        None
    } else {
        crate::identity::local_host_fingerprint()
    };
    merge_with_identity(saved, found, manual, local, show_self, own.as_deref())
}
pub fn merge_with_identity(
    saved: &[SavedHost],
    found: &[Found],
    manual: Option<Endpoint>,
    local: &[IpAddr],
    show_self: bool,
    own: Option<&str>,
) -> Vec<Row> {
    let is_self = |e: &Endpoint| {
        e.port == 7455
            && (e
                .host
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback() || local.contains(&ip))
                || e.host.eq_ignore_ascii_case("localhost"))
    };
    let mut rows: Vec<_> = saved
        .iter()
        .map(|h| Row {
            id: Some(h.id.clone()),
            name: h.name.clone(),
            os: h.os,
            addresses: h.endpoints(),
            door: Door::PairingRequired,
            nearby: false,
        })
        .collect();
    for f in found {
        // The host advertises this SPKI-derived hostname, not a k TXT property.
        // It is only a self-hiding hint, never an authenticated saved identity.
        if !show_self
            && own.is_some_and(|own| {
                sill_core::identity::decode(own, 32).ok().is_some_and(|fp| {
                    f.hostname.as_deref().is_some_and(|name| {
                        name.eq_ignore_ascii_case(&format!(
                            "sill-{}.local.",
                            sill_core::identity::mac_id(&fp.try_into().unwrap())
                        ))
                    })
                })
            })
        {
            continue;
        }
        let matched = saved.iter().position(|h| {
            f.door != Door::Plain
                && f.tag
                    .as_ref()
                    .zip(h.recognition_key.as_ref())
                    .is_some_and(|(t, k)| recognizes(t, k))
        });
        if let Some(i) = matched {
            let last = saved[i].last_worked.as_ref();
            let mut addresses: Vec<_> = last.into_iter().cloned().collect();
            for a in f.addresses.iter().chain(&rows[i].addresses) {
                if !addresses.contains(a) {
                    addresses.push(a.clone());
                }
            }
            rows[i].addresses = addresses;
            rows[i].nearby = true;
            if f.os.is_some() {
                rows[i].os = HostOs::from_wire(f.os.as_deref());
            }
        } else {
            rows.push(Row {
                id: None,
                name: f.name.clone(),
                os: HostOs::from_wire(f.os.as_deref()),
                addresses: f.addresses.clone(),
                door: f.door,
                nearby: true,
            });
        }
    }
    if let Some(e) = manual
        && !rows.iter().any(|r| r.addresses.contains(&e))
    {
        rows.push(Row {
            id: None,
            name: e.host.clone(),
            os: HostOs::Mac,
            addresses: vec![e],
            door: Door::PairingRequired,
            nearby: false,
        });
    }
    rows.retain(|r| {
        show_self
            || match (r.id.as_deref(), own) {
                (Some(id), Some(own)) => id != own,
                _ => r.addresses.is_empty() || !r.addresses.iter().all(&is_self),
            }
    });
    rows
}
pub fn browse(seconds: Duration) -> Result<Vec<Found>> {
    browse_updates(Some(seconds), &mut |_| true)
}
/// Persistent mDNS subscription. Returning false stops and shuts down the daemon.
/// The callback runs on the caller's thread after changes and every 250 ms for cancellation.
pub fn watch(callback: &mut impl FnMut(Vec<Found>) -> bool) -> Result<()> {
    browse_updates(None, callback).map(|_| ())
}
fn browse_updates(
    seconds: Option<Duration>,
    callback: &mut impl FnMut(Vec<Found>) -> bool,
) -> Result<Vec<Found>> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    let daemon = ServiceDaemon::new()?;
    let result = (|| {
        let rx = daemon.browse("_sill._tcp.local.")?;
        let until = seconds.map(|s| Instant::now() + s);
        let mut found = HashMap::new();
        loop {
            let left = if let Some(until) = until {
                let Some(left) = until.checked_duration_since(Instant::now()) else {
                    break;
                };
                left.min(Duration::from_millis(250))
            } else {
                Duration::from_millis(250)
            };
            match rx.recv_timeout(left) {
                Ok(ServiceEvent::ServiceResolved(s)) => {
                    // Preserve prior TXT if a subsequent resolution provides none.
                    let old: Option<&Found> = found.get(s.get_fullname());
                    let (d, t, os) = if s.get_properties().iter().next().is_none() {
                        old.map(|o| (o.door, o.tag.clone(), o.os.clone()))
                            .unwrap_or((Door::Plain, None, None))
                    } else {
                        // Android accepts p/P, but only lowercase r.
                        let prop = |key: &str| {
                            s.get_properties()
                                .iter()
                                .find(|p| p.key() == key)
                                .map(|p| p.val_str())
                        };
                        (
                            door(prop("p").or_else(|| prop("P"))),
                            prop("r").map(str::to_owned),
                            prop("os")
                                .filter(|v| !v.is_empty())
                                .map(str::to_ascii_lowercase),
                        )
                    };
                    let mut addresses: Vec<_> = s
                        .get_addresses()
                        .iter()
                        .map(|a| Endpoint {
                            host: a.to_string(),
                            port: s.get_port(),
                        })
                        .collect();
                    addresses.sort_by_key(|e| (e.host.contains(':'), e.host.clone()));
                    let name = s
                        .get_fullname()
                        .strip_suffix("._sill._tcp.local.")
                        .unwrap_or(s.get_fullname())
                        .to_owned();
                    found.insert(
                        s.get_fullname().to_owned(),
                        Found {
                            name,
                            addresses,
                            door: d,
                            tag: t,
                            hostname: Some(s.get_hostname().to_owned()),
                            os,
                        },
                    );
                }
                Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                    found.remove(&name);
                }
                Err(e) if rx.is_disconnected() => {
                    anyhow::bail!("mDNS subscription stopped: {e}");
                }
                _ => {}
            }
            let mut snapshot: Vec<_> = found.values().cloned().collect();
            snapshot.sort_by(|a, b| a.name.cmp(&b.name));
            if !callback(snapshot) {
                break;
            }
        }
        let mut out: Vec<_> = found.into_values().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    })();
    let _ = daemon.stop_browse("_sill._tcp.local.");
    if let Ok(done) = daemon.shutdown() {
        let _ = done.recv_timeout(Duration::from_secs(1));
    }
    result
}
pub fn local_addresses() -> Vec<IpAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.ip())
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn txt_and_recognition() {
        assert_eq!(door(None), Door::Plain);
        assert_eq!(door(Some("0")), Door::Open);
        for p in ["1", "", "future"] {
            assert_eq!(door(Some(p)), Door::PairingRequired);
        }
        let key = sill_core::identity::encode(&[0x11; 32]);
        assert!(recognizes("oaKjpKWmL4V47Ctm", &key));
        assert!(!recognizes("oaKjpKWmL4V47Ctn", &key));
    }
    #[test]
    fn live_routes_keep_last_worked_then_ipv4_before_ipv6() {
        let key = sill_core::identity::encode(&[0x11; 32]);
        let last = Endpoint::parse("previous:80").unwrap();
        let mut h: SavedHost = serde_json::from_value(serde_json::json!({
            "id":sill_core::identity::encode(&[1;32]),"name":"host","addresses":[{"host":"typed","port":7455}],
            "port":7455,"recognitionKey":key,"lastWorked":{"host":"previous","port":80}
        })).unwrap();
        let v4 = Endpoint::parse("192.168.1.2:123").unwrap();
        let v6 = Endpoint::parse("[2001:db8::1]:123").unwrap();
        let found = Found {
            name: "host".into(),
            addresses: vec![v4.clone(), v6.clone()],
            door: Door::PairingRequired,
            tag: Some("oaKjpKWmL4V47Ctm".into()),
            os: None,
            hostname: None,
        };
        assert_eq!(
            &merge(&[h.clone()], std::slice::from_ref(&found), None, &[], true)[0].addresses[..3],
            &[last, v4.clone(), v6.clone()]
        );
        h.last_worked = None;
        assert_eq!(
            &merge(&[h], &[found], None, &[], true)[0].addresses[..2],
            &[v4, v6]
        );
    }
    #[test]
    fn nearby_row_takes_os_from_txt() {
        let found = |os: Option<&str>| Found {
            name: "pc".into(),
            addresses: vec![Endpoint::parse("192.168.1.2:7455").unwrap()],
            door: Door::PairingRequired,
            tag: None,
            os: os.map(str::to_owned),
            hostname: None,
        };
        let row = |os| merge(&[], &[found(os)], None, &[], true).remove(0).os;
        assert_eq!(row(Some("windows")), HostOs::Windows);
        assert_eq!(row(Some("macos")), HostOs::Mac);
        assert_eq!(row(None), HostOs::Mac);
    }
    #[test]
    fn hide_self_and_manual_merge() {
        let e = Endpoint::parse("127.0.0.1").unwrap();
        assert!(merge(&[], &[], Some(e.clone()), &[], false).is_empty());
        assert_eq!(merge(&[], &[], Some(e), &[], true).len(), 1);
    }
}

#[cfg(test)]
mod self_identity_tests {
    use super::*;
    #[test]
    fn fingerprint_hides_remote_route_and_dev_override_restores_it() {
        let own = sill_core::identity::encode(&[1; 32]);
        let h: SavedHost = serde_json::from_value(serde_json::json!({"id":own,"name":"self","addresses":[{"host":"remote-alias.ts.net","port":7455}],"port":7455})).unwrap();
        let found = Found {
            name: "self".into(),
            addresses: h.addresses.clone(),
            door: Door::Open,
            tag: None,
            os: None,
            hostname: Some(format!(
                "sill-{}.local.",
                sill_core::identity::mac_id(&[1; 32])
            )),
        };
        assert!(
            merge_with_identity(
                std::slice::from_ref(&h),
                std::slice::from_ref(&found),
                None,
                &[],
                false,
                Some(&own)
            )
            .is_empty()
        );
        assert_eq!(
            merge_with_identity(&[h], &[found], None, &[], true, Some(&own)).len(),
            2
        );
        let local = "100.64.1.2".parse().unwrap();
        assert!(
            merge_with_identity(
                &[],
                &[],
                Some(Endpoint::parse("100.64.1.2").unwrap()),
                &[local],
                false,
                None
            )
            .is_empty()
        );
    }
}

#[cfg(test)]
mod route_safety_tests {
    use super::*;
    #[test]
    fn discovery_cannot_create_saved_ids_and_fallback_keeps_tunnels_and_remote_routes() {
        let found = Found {
            name: "spoof".into(),
            os: None,
            hostname: Some("attacker.local.".into()),
            addresses: vec![Endpoint::parse("10.0.0.2").unwrap()],
            door: Door::Open,
            tag: None,
        };
        let rows = merge_with_identity(&[], &[found], None, &[], false, None);
        assert!(rows[0].id.is_none());
        let tunnel = Endpoint::parse("127.0.0.1:7456").unwrap();
        assert_eq!(
            merge_with_identity(&[], &[], Some(tunnel), &[], false, None).len(),
            1
        );
        let saved: SavedHost = serde_json::from_value(serde_json::json!({"id":sill_core::identity::encode(&[2;32]),"name":"remote","addresses":[{"host":"10.0.0.2","port":7455},{"host":"remote.ts.net","port":7455}],"port":7455})).unwrap();
        assert_eq!(
            merge_with_identity(
                &[saved],
                &[],
                None,
                &["10.0.0.2".parse().unwrap()],
                false,
                None
            )
            .len(),
            1
        );
    }
}
