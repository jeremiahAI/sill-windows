use crate::identity::{self, Identity};
use anyhow::Result;
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, SubjectPublicKeyInfoDer, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use std::sync::Arc;
#[derive(Debug)]
struct P256Clients {
    provider: Arc<rustls::crypto::CryptoProvider>,
    roots: Vec<DistinguishedName>,
}
impl ClientCertVerifier for P256Clients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.roots
    }
    fn verify_client_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        identity::fingerprint(end.as_ref())
            .map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let spki = identity::public_key(cert.as_ref())
            .map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        rustls::crypto::verify_tls13_signature_with_raw_key(
            msg,
            &SubjectPublicKeyInfoDer::from(spki),
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}
pub fn config(id: &Identity) -> Result<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(P256Clients {
        provider: provider.clone(),
        roots: vec![],
    });
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from(id.certificate.clone())],
            PrivatePkcs8KeyDer::from(id.private_key.clone()).into(),
        )?;
    config.alpn_protocols = vec![b"sill/1".to_vec(), b"sill-pair/1".to_vec()];
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    async fn mutual_tls13_and_certificate_fingerprint() {
        handshake(false).await;
    }
    #[tokio::test]
    async fn mutual_tls13_accepts_non_webpki_certificate_profile() {
        handshake(true).await;
    }
    async fn handshake(non_webpki: bool) {
        let hostdir = tempfile::tempdir().unwrap();
        let devdir = tempfile::tempdir().unwrap();
        let host = Identity::load(hostdir.path()).unwrap();
        let device = Identity::load(devdir.path()).unwrap();
        let server = config(&host).unwrap();
        assert_eq!(server.send_tls13_tickets, 0);
        assert!(!server.session_storage.can_cache());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(host.certificate)).unwrap();
        let mut certificate = device.certificate;
        if non_webpki {
            // Keep the SPKI/key, but mark the certificate v1 (WebPKI requires v3).
            let version = certificate
                .windows(5)
                .position(|w| w == [0xa0, 3, 2, 1, 2])
                .unwrap();
            certificate[version + 4] = 0;
        }
        let key = rustls::crypto::ring::sign::any_supported_type(
            &PrivatePkcs8KeyDer::from(device.private_key).into(),
        )
        .unwrap();
        let certified =
            rustls::sign::CertifiedKey::new(vec![CertificateDer::from(certificate)], key);
        if non_webpki {
            assert!(certified.keys_match().is_err());
        }
        let mut client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_client_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(certified)));
        client.alpn_protocols = vec![b"sill-pair/1".to_vec()];
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let expected = device.fingerprint;
        let task = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
            let mut stream = acceptor.accept(server_io).await.unwrap();
            assert_eq!(
                stream.get_ref().1.protocol_version(),
                Some(rustls::ProtocolVersion::TLSv1_3)
            );
            assert_eq!(
                stream.get_ref().1.alpn_protocol(),
                Some(&b"sill-pair/1"[..])
            );
            assert_eq!(
                identity::fingerprint(stream.get_ref().1.peer_certificates().unwrap()[0].as_ref())
                    .unwrap(),
                expected
            );
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            assert_eq!(byte, [42]);
            stream.write_all(&[43]).await.unwrap();
        });
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let mut stream = connector
            .connect("sill".try_into().unwrap(), client_io)
            .await
            .unwrap();
        stream.write_all(&[42]).await.unwrap();
        let mut reply = [0];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [43]);
        task.await.unwrap();
    }
    #[test]
    fn verifier_rejects_other_curves_and_malformed_der() {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let v = P256Clients {
            provider,
            roots: vec![],
        };
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["sill".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1800000000));
        assert!(v.verify_client_cert(cert.der(), &[], now).is_err());
        assert!(
            v.verify_client_cert(&CertificateDer::from(vec![1, 2, 3]), &[], now)
                .is_err()
        );
        assert!(v.client_auth_mandatory());
    }
}

#[derive(Debug)]
struct PinnedServer {
    pin: Option<[u8; 32]>,
    signatures: P256Clients,
}
impl rustls::client::danger::ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, Error> {
        use subtle::ConstantTimeEq;
        let fp = identity::fingerprint(end.as_ref())
            .map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if self.pin.is_some_and(|pin| !bool::from(fp.ct_eq(&pin))) {
            return Err(Error::General("host SPKI pin mismatch".into()));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.signatures.verify_tls12_signature(msg, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.signatures.verify_tls13_signature(msg, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.signatures.supported_verify_schemes()
    }
}
/// TLS 1.3 with mutual P-256 identity, SPKI pinning, and no session resumption.
/// Dial with SNI `sill`; TlsLink checks the negotiated Sill ALPN after handshake.
pub fn client_config(id: &Identity, pin: [u8; 32], alpn: &str) -> Result<rustls::ClientConfig> {
    client_config_inner(id, Some(pin), alpn)
}
/// Code pairing authenticates the initially unpinned P-256 host with both HMAC proofs.
/// This entry point cannot be used for a session.
pub fn pairing_client_config(id: &Identity) -> Result<rustls::ClientConfig> {
    client_config_inner(id, None, "sill-pair/1")
}
/// Explicit address connections to plain hosts may have no saved server pin.
/// Real hosts still require a paired client certificate and reject this before
/// startup. Callers must prefer an existing saved pin and never downgrade it.
pub fn plain_client_config(id: &Identity) -> Result<rustls::ClientConfig> {
    client_config_inner(id, None, "sill/1")
}
fn client_config_inner(
    id: &Identity,
    pin: Option<[u8; 32]>,
    alpn: &str,
) -> Result<rustls::ClientConfig> {
    anyhow::ensure!(
        matches!(alpn, "sill/1" | "sill-pair/1"),
        "unexpected Sill ALPN"
    );
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = PinnedServer {
        pin,
        signatures: P256Clients {
            provider: provider.clone(),
            roots: vec![],
        },
    };
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(
            vec![CertificateDer::from(id.certificate.clone())],
            PrivatePkcs8KeyDer::from(id.private_key.clone()).into(),
        )?;
    config.alpn_protocols = vec![alpn.as_bytes().to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}
