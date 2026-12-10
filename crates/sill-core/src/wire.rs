#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Picture {
    Source,
    Secure,
    Placeholder,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoTag {
    pub picture: Picture,
    pub epoch: u64,
}

use anyhow::{Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HEADER_LEN: usize = 14;
pub const CLIENT_CAP: usize = 1024 * 1024;
pub const PAIR_CAP: usize = 4096;
pub mod kind {
    pub const PARAMETER_SETS: u8 = 0;
    pub const FRAME: u8 = 1;
    pub const WINDOW_LIST: u8 = 2;
    pub const THUMBNAIL: u8 = 3;
    pub const APP_ICON: u8 = 4;
    pub const APP_LIST: u8 = 5;
    pub const LAUNCH_APP: u8 = 7;
    pub const CURSOR_SHAPE: u8 = 14;
    pub const WINDOW_COMMAND: u8 = 15;
    pub const MAC_INFO: u8 = 18;
    pub const MAC_MENU: u8 = 24;
    pub const PRESS_MENU_ITEM: u8 = 25;
    pub const MAC_POINTER: u8 = 26;
    pub const FETCH_MENU: u8 = 27;
    pub const CLIPBOARD: u8 = 32;
    pub const NEXT_DISPLAY: u8 = 47;
    pub const TEXT_FOCUS: u8 = 64;
    pub const SELECT_SOURCE: u8 = 6;
    pub const INPUT: u8 = 8;
    pub const VIEWPORT: u8 = 9;
    pub const PING: u8 = 10;
    pub const PONG: u8 = 11;
    pub const CLIENT_STATS: u8 = 12;
    pub const TICK: u8 = 13;
    pub const HOST_SETTINGS: u8 = 16;
    pub const CHANGE_SETTINGS: u8 = 17;
    pub const PAIR_REQUEST: u8 = 19;
    pub const PAIR_RESULT: u8 = 20;
    pub const GOODBYE: u8 = 22;
    pub const HELLO: u8 = 23;
    pub const AUDIO: u8 = 43;
    pub const KEYFRAME_REQUEST: u8 = 44;
}
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Local-only provenance, never serialized onto the Android wire.
    pub video: Option<VideoTag>,
    pub kind: u8,
    pub timestamp: f64,
    pub keyframe: bool,
    pub payload: Vec<u8>,
}
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
impl Message {
    pub fn new(kind: u8, payload: Vec<u8>) -> Self {
        Self {
            video: None,
            kind,
            timestamp: now(),
            keyframe: false,
            payload,
        }
    }
    pub fn json(kind: u8, value: &impl serde::Serialize) -> Result<Self> {
        Ok(Self::new(kind, serde_json::to_vec(value)?))
    }
    pub fn header(&self) -> Result<[u8; HEADER_LEN]> {
        let cap = if self.kind == kind::FRAME {
            32 << 20
        } else {
            4 << 20
        };
        ensure!(self.payload.len() <= cap, "outgoing payload exceeds cap");
        let mut h = [0; HEADER_LEN];
        h[0] = self.kind;
        h[1..9].copy_from_slice(&self.timestamp.to_be_bytes());
        h[9] = u8::from(self.keyframe);
        h[10..14].copy_from_slice(&(self.payload.len() as u32).to_be_bytes());
        Ok(h)
    }
    pub async fn read(reader: &mut (impl AsyncRead + Unpin), cap: usize) -> Result<Self> {
        let mut h = [0; HEADER_LEN];
        reader.read_exact(&mut h).await?;
        let len = u32::from_be_bytes(h[10..14].try_into()?) as usize;
        ensure!(len <= cap, "incoming payload {len} exceeds {cap}");
        let mut payload = vec![0; len];
        reader.read_exact(&mut payload).await?;
        Ok(Self {
            video: None,
            kind: h[0],
            timestamp: f64::from_be_bytes(h[1..9].try_into()?),
            keyframe: h[9] == 1,
            payload,
        })
    }
    pub async fn write(&self, writer: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        writer.write_all(&self.header()?).await?;
        writer.write_all(&self.payload).await?;
        writer.flush().await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn kotlin_framing_and_unknown() {
        let m = Message {
            video: None,
            kind: kind::PONG,
            timestamp: 12.5,
            keyframe: true,
            payload: vec![1, 2, 3],
        };
        assert_eq!(
            m.header().unwrap(),
            [11, 64, 41, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 3]
        );
        let mut bytes = Vec::new();
        m.write(&mut bytes).await.unwrap();
        Message::new(200, vec![4, 5])
            .write(&mut bytes)
            .await
            .unwrap();
        Message::new(kind::TICK, vec![])
            .write(&mut bytes)
            .await
            .unwrap();
        let mut r = bytes.as_slice();
        assert_eq!(Message::read(&mut r, CLIENT_CAP).await.unwrap(), m);
        assert_eq!(Message::read(&mut r, CLIENT_CAP).await.unwrap().kind, 200);
        assert_eq!(
            Message::read(&mut r, CLIENT_CAP).await.unwrap().kind,
            kind::TICK
        );
    }
    #[tokio::test]
    async fn oversized_and_truncated() {
        let mut h = [0; 14];
        h[10..14].copy_from_slice(&((CLIENT_CAP + 1) as u32).to_be_bytes());
        assert!(Message::read(&mut h.as_slice(), CLIENT_CAP).await.is_err());
        h[10..14].copy_from_slice(&1u32.to_be_bytes());
        assert!(Message::read(&mut h.as_slice(), CLIENT_CAP).await.is_err());
        assert!(
            Message::read(&mut [0u8; 13].as_slice(), CLIENT_CAP)
                .await
                .is_err()
        );
    }
}
