use crate::{
    hosts::{Endpoint, HostStore, SavedHost},
    keymap::{HostOs, KeyMode},
};
use anyhow::{Context, Result, ensure};
use sill_core::{
    identity::{self, Identity},
    link::{Lane, Link, TlsLink},
    pairing,
    payloads::{PairRequest, PairResult},
    wire::kind,
};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;

pub async fn dial(
    id: &Identity,
    endpoint: &Endpoint,
    pin: Option<[u8; 32]>,
    alpn: &str,
) -> Result<TlsLink<TcpStream>> {
    ensure!(
        pin.is_some() || alpn == "sill-pair/1",
        "session must be pinned"
    );
    let config = if let Some(pin) = pin {
        sill_core::tls::client_config(id, pin, alpn)?
    } else {
        sill_core::tls::pairing_client_config(id)?
    };
    dial_config(Arc::new(config), endpoint, alpn).await
}
pub(crate) async fn dial_config(
    config: Arc<rustls::ClientConfig>,
    endpoint: &Endpoint,
    alpn: &str,
) -> Result<TlsLink<TcpStream>> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port)).await?;
        tcp.set_nodelay(true)?;
        socket2::SockRef::from(&tcp).set_keepalive(true)?;
        let _ = socket2::SockRef::from(&tcp).set_tos_v4(0x88);
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect("sill".try_into()?, tcp)
            .await?;
        let link = TlsLink::new(tls)?;
        ensure!(link.alpn() == alpn, "negotiated wrong ALPN");
        Ok(link)
    })
    .await
    .context("TCP + TLS timed out")?
}
pub fn verify_result(
    result: &PairResult,
    key: &[u8],
    host: &[u8; 32],
    device: &[u8; 32],
) -> Result<()> {
    ensure!(
        result.ok,
        "pairing refused: {} (tries left {:?}, retry after {:?})",
        result.reason.as_deref().unwrap_or("unknown"),
        result.tries_left,
        result.retry_after
    );
    let proof = identity::decode(result.proof.as_deref().context("missing host proof")?, 32)?;
    use subtle::ConstantTimeEq;
    ensure!(
        bool::from(pairing::proof(key, host, device, false).ct_eq(proof.as_slice())),
        "host did not prove knowledge of code; nothing saved"
    );
    ensure!(
        result.mac_id.as_deref() == Some(&identity::mac_id(host)),
        "pairing result names another key"
    );
    Ok(())
}
pub async fn by_code(
    id: &Identity,
    endpoint: &Endpoint,
    code: &str,
    store: &HostStore,
) -> Result<SavedHost> {
    let code = pairing::normalize(code)
        .context("code must have 12 ASCII digits and a valid Damm check digit")?;
    let mut link = dial(id, endpoint, None, "sill-pair/1").await?;
    let host = link.peer_key();
    let key = tokio::task::spawn_blocking(move || pairing::code_key(&code, &host)).await?;
    exchange(id, endpoint, store, &mut link, &key, "code").await
}
async fn exchange(
    id: &Identity,
    endpoint: &Endpoint,
    store: &HostStore,
    link: &mut TlsLink<TcpStream>,
    key: &[u8],
    method: &str,
) -> Result<SavedHost> {
    let host = link.peer_key();
    let result = async {
        let req = PairRequest {
            v: 1,
            method: method.into(),
            proof: identity::encode(&pairing::proof(key, &host, &id.fingerprint, true)),
            name: crate::identity::computer_name(),
            model: Some("Windows PC".into()),
        };
        link.send(
            kind::PAIR_REQUEST,
            &serde_json::to_vec(&req)?,
            Lane::Control,
        )
        .await?;
        let msg = tokio::time::timeout(Duration::from_secs(15), link.receive()).await??;
        ensure!(
            msg.kind == kind::PAIR_RESULT && msg.payload.len() <= 4096,
            "unexpected pairing response"
        );
        let r: PairResult = serde_json::from_slice(&msg.payload)?;
        verify_result(&r, key, &host, &id.fingerprint)?;
        let mut saved = store
            .load()?
            .into_iter()
            .find(|h| h.id == identity::encode(&host))
            .unwrap_or(SavedHost {
                id: identity::encode(&host),
                name: "Mac".into(),
                addresses: vec![],
                port: endpoint.port,
                os: HostOs::Mac,
                platform: None,
                key_mode: KeyMode::MacShortcuts,
                recognition_key: None,
                info_issued_at: 0.,
                last_connected: None,
                last_worked: None,
                discovered: vec![],
            });
        let name = pairing::safe_text(r.name.as_deref().unwrap_or(""), 64);
        if !name.is_empty() {
            saved.name = name;
        }
        if let Some(k) = &r.recognition_key {
            identity::decode(k, 32)?;
        }
        saved.recognition_key = r.recognition_key;
        if !saved.addresses.contains(endpoint) {
            saved.addresses.insert(0, endpoint.clone());
        }
        saved.last_worked = Some(endpoint.clone());
        store.upsert(saved.clone())?;
        Ok(saved)
    }
    .await;
    let _ = link.close().await;
    result
}
pub async fn by_link(id: &Identity, raw: &str, store: &HostStore) -> Result<SavedHost> {
    let link = crate::address::PairLink::parse(raw)?;
    let mut last = anyhow::anyhow!("No address answered");
    for endpoint in &link.endpoints {
        match dial(id, endpoint, Some(link.pin), "sill-pair/1").await {
            Ok(mut transport) => {
                let mut saved =
                    exchange(id, endpoint, store, &mut transport, &link.secret, "qr").await?;
                for address in &link.endpoints {
                    if crate::hosts::keepable(&address.host, false)
                        && !saved.addresses.contains(address)
                    {
                        saved.addresses.push(address.clone());
                    }
                }
                store.upsert(saved.clone())?;
                return Ok(saved);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}
/// Dial only to identify the peer. No application message may be sent until
/// its TLS SPKI has been matched to an existing saved record.
pub async fn plain(
    id: &Identity,
    endpoint: &Endpoint,
    store: &HostStore,
) -> Result<(SavedHost, TlsLink<TcpStream>)> {
    let config = sill_core::tls::plain_client_config(id)?;
    let mut link = dial_config(Arc::new(config), endpoint, "sill/1").await?;
    let Some(mut host) = store
        .load()?
        .into_iter()
        .find(|h| h.id == identity::encode(&link.peer_key()))
    else {
        let _ = link.close().await;
        return Err(crate::session::PairingNeeded.into());
    };
    if !host.addresses.contains(endpoint) {
        host.addresses.push(endpoint.clone());
    }
    host.last_worked = Some(endpoint.clone());
    Ok((host, link))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn device_pairs_with_core_host_over_loopback() {
        pair_loopback(false).await;
    }
    #[tokio::test]
    async fn link_pairs_with_core_pairing_window() {
        pair_loopback(true).await;
    }
    async fn pair_loopback(qr: bool) {
        let d = tempfile::tempdir().unwrap();
        let h = tempfile::tempdir().unwrap();
        let device = Identity::load(d.path()).unwrap();
        let mut host = Identity::load(h.path()).unwrap();
        let mut window = pairing::PairingWindow::new(&host.fingerprint);
        let code = window.code.clone();
        let devfp = device.fingerprint;
        let hostfp = host.fingerprint;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = Endpoint::parse(&listener.local_addr().unwrap().to_string()).unwrap();
        let raw = window
            .link(
                &hostfp,
                "Loopback",
                &["127.0.0.1".into(), "other.ts.net".into()],
            )
            .replace("p=7455", &format!("p={}", ep.port));
        let acceptor =
            tokio_rustls::TlsAcceptor::from(Arc::new(sill_core::tls::config(&host).unwrap()));
        let server = tokio::spawn(async move {
            let (tcp, peer) = listener.accept().await.unwrap();
            let mut link = TlsLink::new(acceptor.accept(tcp).await.unwrap()).unwrap();
            assert_eq!(link.peer_key(), devfp);
            let m = link.receive().await.unwrap();
            assert_eq!(m.kind, kind::PAIR_REQUEST);
            let r: PairRequest = serde_json::from_slice(&m.payload).unwrap();
            let answer = window.exchange(&r, &link.peer_key(), &host, "Loopback", peer.ip());
            assert!(answer.ok);
            host.add_device(&devfp, r.name, r.model).unwrap();
            assert!(host.paired(&devfp));
            link.send(
                kind::PAIR_RESULT,
                &serde_json::to_vec(&answer).unwrap(),
                Lane::Control,
            )
            .await
            .unwrap();
            link.close().await.unwrap();
        });
        let store = HostStore::new(d.path());
        let saved = if qr {
            by_link(&device, &raw, &store).await.unwrap()
        } else {
            by_code(&device, &ep, &code, &store).await.unwrap()
        };
        if qr {
            assert!(saved.addresses.contains(&Endpoint {
                host: "other.ts.net".into(),
                port: ep.port
            }));
        }
        assert_eq!(saved.pin().unwrap(), hostfp);
        assert_eq!(store.load().unwrap()[0].id, saved.id);
        server.await.unwrap();
    }
    #[test]
    fn rejects_forged_or_cross_bound_result() {
        let h = [1; 32];
        let d = [2; 32];
        let k = [3; 32];
        let mut r = PairResult {
            ok: true,
            proof: Some(identity::encode(&pairing::proof(&k, &h, &d, false))),
            mac_id: Some(identity::mac_id(&h)),
            ..Default::default()
        };
        assert!(verify_result(&r, &k, &h, &d).is_ok());
        assert!(verify_result(&r, &k, &h, &[9; 32]).is_err());
        r.mac_id = Some("wrong".into());
        assert!(verify_result(&r, &k, &h, &d).is_err());
        r.proof = None;
        assert!(verify_result(&r, &k, &h, &d).is_err());
    }
}
