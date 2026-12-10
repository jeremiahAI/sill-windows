//! Framed Sill transport. TCP serializes every lane onto the same TLS connection.
use crate::{
    identity,
    wire::{Message, kind},
};
use anyhow::{Context, Result, ensure};
use std::future::Future;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    Control,
    Video,
    Audio,
    Bulk,
}

/// Futures are Send so callers can run a link on a Tokio task. A cancelled send or
/// receive may have consumed a partial frame: close the link instead of retrying.
pub trait Link: Send {
    fn send(
        &mut self,
        kind: u8,
        payload: &[u8],
        lane: Lane,
    ) -> impl Future<Output = Result<()>> + Send;
    fn receive(&mut self) -> impl Future<Output = Result<Message>> + Send;
    fn peer_key(&self) -> [u8; 32];
    fn alpn(&self) -> &str;
    fn close(&mut self) -> impl Future<Output = Result<()>> + Send;
}

pub struct TlsLink<T> {
    stream: tokio_rustls::TlsStream<T>,
    peer_key: [u8; 32],
    alpn: String,
    closed: bool,
}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TlsLink<T> {
    /// Split only after authentication. A dedicated reader must keep each receive
    /// future alive until completion; timer cancellation must never lose framing.
    pub fn into_split(
        self,
    ) -> (
        tokio::io::ReadHalf<tokio_rustls::TlsStream<T>>,
        tokio::io::WriteHalf<tokio_rustls::TlsStream<T>>,
    ) {
        tokio::io::split(self.stream)
    }
    /// Accepts either a client or server stream after its TLS handshake completes.
    pub fn new(stream: impl Into<tokio_rustls::TlsStream<T>>) -> Result<Self> {
        let stream = stream.into();
        let (_, connection) = stream.get_ref();
        let cert = connection
            .peer_certificates()
            .and_then(|c| c.first())
            .context("missing peer certificate")?;
        let peer_key = identity::fingerprint(cert.as_ref())?;
        let alpn = std::str::from_utf8(connection.alpn_protocol().context("missing Sill ALPN")?)?
            .to_owned();
        ensure!(
            matches!(alpn.as_str(), "sill/1" | "sill-pair/1"),
            "unexpected Sill ALPN"
        );
        Ok(Self {
            stream,
            peer_key,
            alpn,
            closed: false,
        })
    }
}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Link for TlsLink<T> {
    async fn send(&mut self, kind: u8, payload: &[u8], _lane: Lane) -> Result<()> {
        ensure!(!self.closed, "link is closed");
        Message::new(kind, payload.to_vec())
            .write(&mut self.stream)
            .await
    }
    async fn receive(&mut self) -> Result<Message> {
        ensure!(!self.closed, "link is closed");
        // A viewer must accept host frames up to 32 MiB. All other kinds cap at 4 MiB.
        let mut header = [0u8; crate::wire::HEADER_LEN];
        use tokio::io::AsyncReadExt;
        self.stream.read_exact(&mut header).await?;
        let len = u32::from_be_bytes(header[10..14].try_into()?) as usize;
        let cap = if self.alpn == "sill-pair/1" {
            crate::wire::PAIR_CAP
        } else if header[0] == kind::FRAME {
            32 << 20
        } else {
            4 << 20
        };
        ensure!(len <= cap, "incoming payload {len} exceeds {cap}");
        let mut payload = vec![0; len];
        self.stream.read_exact(&mut payload).await?;
        Ok(Message {
            video: None,
            kind: header[0],
            timestamp: f64::from_be_bytes(header[1..9].try_into()?),
            keyframe: header[9] == 1,
            payload,
        })
    }
    fn peer_key(&self) -> [u8; 32] {
        self.peer_key
    }
    fn alpn(&self) -> &str {
        &self.alpn
    }
    async fn close(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            self.stream.shutdown().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity::Identity, tls};
    use std::{sync::Arc, time::Duration};
    use tokio::net::{TcpListener, TcpStream};

    async fn pair(alpn: &'static str, bad_pin: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let h = tempfile::tempdir().unwrap();
            let d = tempfile::tempdir().unwrap();
            let host = Identity::load(h.path()).unwrap();
            let device = Identity::load(d.path()).unwrap();
            let host_fp = host.fingerprint;
            let device_fp = device.fingerprint;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls::config(&host).unwrap()));
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let stream = acceptor.accept(tcp).await;
                if bad_pin {
                    assert!(stream.is_err());
                    return;
                }
                let mut link = TlsLink::new(stream.unwrap()).unwrap();
                assert_eq!(link.peer_key(), device_fp);
                assert_eq!(link.alpn(), alpn);
                for lane in [Lane::Control, Lane::Video, Lane::Audio, Lane::Bulk] {
                    let message = link.receive().await.unwrap();
                    assert_eq!(message.kind, kind::PING);
                    assert_eq!(message.payload, b"ping");
                    link.send(kind::PONG, b"pong", lane).await.unwrap();
                }
                // Graceful TLS EOF, then idempotent shutdown.
                assert!(link.receive().await.is_err());
                link.close().await.unwrap();
                link.close().await.unwrap();
            });
            let config =
                tls::client_config(&device, if bad_pin { [0; 32] } else { host_fp }, alpn).unwrap();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let stream = connector
                .connect(
                    "sill".try_into().unwrap(),
                    TcpStream::connect(address).await.unwrap(),
                )
                .await;
            if bad_pin {
                assert!(stream.is_err());
            } else {
                let mut link = TlsLink::new(stream.unwrap()).unwrap();
                assert_eq!(link.peer_key(), host_fp);
                assert_eq!(link.alpn(), alpn);
                for lane in [Lane::Control, Lane::Video, Lane::Audio, Lane::Bulk] {
                    link.send(kind::PING, b"ping", lane).await.unwrap();
                    let message = link.receive().await.unwrap();
                    assert_eq!(message.kind, kind::PONG);
                    assert_eq!(message.payload, b"pong");
                }
                link.close().await.unwrap();
                assert!(link.send(kind::PING, b"", Lane::Control).await.is_err());
                assert!(link.receive().await.is_err());
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn session_loopback() {
        pair("sill/1", false).await;
    }
    #[tokio::test]
    async fn pairing_loopback() {
        pair("sill-pair/1", false).await;
    }
    #[tokio::test]
    async fn wrong_host_pin_is_rejected() {
        pair("sill/1", true).await;
    }
}
