//! Kind 18 signs the exact inner JSON bytes, never the outer envelope.
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::DecodePrivateKey,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct SignedHostInfo {
    pub info: String,
    pub key: String,
    pub sig: String,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub v: u32,
    #[serde(rename = "macID")]
    pub mac_id: String,
    pub name: String,
    pub issued_at: f64,
    pub remote_access: bool,
    pub remote_port: u16,
    pub internet: bool,
    pub addresses: Vec<HostAddress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct HostAddress {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub kind: String,
    pub via: String,
}
pub fn sign(private_key: &[u8], info: &[u8]) -> Result<SignedHostInfo> {
    let key = SigningKey::from_pkcs8_der(private_key)?;
    let sig: Signature = key.sign(info);
    Ok(SignedHostInfo {
        info: STANDARD.encode(info),
        key: STANDARD.encode(key.verifying_key().to_encoded_point(false).as_bytes()),
        sig: STANDARD.encode(sig.to_der().as_bytes()),
    })
}
