//! Platform-neutral HEVC wire validation, decoder contract and Android recovery clock.
use anyhow::{Context, Result, ensure};
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameters {
    pub length: usize,
    pub sets: Vec<Vec<u8>>,
}
impl Parameters {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= 2 && (1..=4).contains(&bytes[0]),
            "invalid NAL prefix width"
        );
        let mut rest = &bytes[2..];
        let mut sets = vec![];
        for _ in 0..bytes[1] {
            let n = u16::from_be_bytes(
                rest.get(..2)
                    .context("truncated parameter length")?
                    .try_into()?,
            ) as usize;
            rest = &rest[2..];
            let nal = rest.get(..n).context("truncated parameter NAL")?;
            ensure!(n >= 2, "empty parameter NAL");
            sets.push(nal.to_vec());
            rest = &rest[n..];
        }
        ensure!(rest.is_empty(), "trailing parameter bytes");
        ensure!(
            (32..=34).all(|ty| sets.iter().any(|n| (n[0] >> 1) & 63 == ty)),
            "missing VPS/SPS/PPS"
        );
        Ok(Self {
            length: bytes[0] as usize,
            sets,
        })
    }
    pub fn annex_b(&self) -> Vec<u8> {
        self.sets
            .iter()
            .flat_map(|n| [&[0, 0, 0, 1][..], n.as_slice()].concat())
            .collect()
    }
    pub fn frame(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        ensure!(!bytes.is_empty(), "empty access unit");
        let mut rest = bytes;
        let mut out = Vec::with_capacity(bytes.len() + 64);
        while !rest.is_empty() {
            let prefix = rest.get(..self.length).context("truncated NAL prefix")?;
            let n = prefix.iter().fold(0usize, |n, b| (n << 8) | *b as usize);
            rest = &rest[self.length..];
            let nal = rest.get(..n).context("truncated frame NAL")?;
            ensure!(n > 0, "empty frame NAL");
            out.extend([0, 0, 0, 1]);
            out.extend(nal);
            rest = &rest[n..];
        }
        Ok(out)
    }
}
#[derive(Clone, Debug)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}
impl Rgba {
    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        image::save_buffer_with_format(
            path,
            &self.bytes,
            self.width,
            self.height,
            image::ColorType::Rgba8,
            image::ImageFormat::Png,
        )?;
        Ok(())
    }
}
/// Presentation failures cannot be repaired by flushing codec references.
#[derive(Debug)]
pub struct FatalPresentation(pub String);
impl std::fmt::Display for FatalPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FatalPresentation {}

pub trait Decoder {
    fn configure(&mut self, p: &Parameters) -> Result<()>;
    /// One complete Annex-B access unit. Returns ALL output frames, even if more than one.
    fn decode(&mut self, annex_b: &[u8], timestamp: f64) -> Result<usize>;
    fn reset(&mut self);
    /// Explicit local device-recreation check; no host setting or graphics-driver reset.
    fn recreate_device(&mut self) -> Result<()> {
        Err(FatalPresentation("decoder has no presentation device".into()).into())
    }
    /// Optional frontend repaint of the latest picture; no new decode or wire event.
    fn redraw(&mut self) -> Result<()> {
        Ok(())
    }
    fn rgba(&mut self) -> Result<Rgba>;
    fn name(&self) -> &str;
    fn adapter(&self) -> &str;
}
#[derive(Default, Debug)]
pub struct Recovery {
    pub open: bool,
    asked: bool,
    repeats: u32,
    last: Option<f64>,
    back: Option<f64>,
}
impl Recovery {
    pub fn interrupted(&mut self, now: f64) {
        if self.open {
            return;
        }
        self.open = true;
        self.asked = false;
        self.repeats = if self
            .back
            .is_some_and(|back| now >= back && now - back < 10.)
        {
            self.repeats + 1
        } else {
            0
        };
    }
    pub fn picture_back(&mut self, now: f64) {
        if self.open {
            self.open = false;
            self.back = Some(now);
        }
    }
    pub fn ask(&mut self, now: f64, streaming: bool, rtt_ms: f64) -> bool {
        if !self.open || !streaming {
            return false;
        }
        if self.asked {
            if self
                .last
                .is_some_and(|last| now < last + 4f64.max(4. * rtt_ms / 1000.))
            {
                return false;
            }
            self.asked = false;
            self.repeats += 1;
        }
        let spacing = (2f64 * 2f64.powi(self.repeats.min(4) as i32)).min(32.);
        if self.last.is_some_and(|last| now < last + spacing) {
            return false;
        }
        self.asked = true;
        self.last = Some(now);
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parameters_and_every_prefix_width() {
        for length in 1..=4 {
            let p = Parameters::parse(&[length, 3, 0, 2, 64, 1, 0, 2, 66, 1, 0, 2, 68, 1]).unwrap();
            let mut bytes = 2u32.to_be_bytes()[4 - length as usize..].to_vec();
            bytes.extend([38, 1]);
            assert_eq!(p.frame(&bytes).unwrap(), [0, 0, 0, 1, 38, 1]);
            bytes.push(0);
            assert!(p.frame(&bytes).is_err());
        }
        assert!(Parameters::parse(&[0, 0]).is_err());
        assert!(Parameters::parse(&[4, 1, 0, 2, 64, 1]).is_err());
    }
    #[test]
    fn recovery_android_backoff_and_calm() {
        let mut r = Recovery::default();
        r.interrupted(0.);
        assert!(r.ask(0., true, 0.));
        assert!(!r.ask(3.9, true, 0.));
        assert!(r.ask(4., true, 0.));
        assert!(!r.ask(8., true, 0.));
        assert!(r.ask(12., true, 0.));
        assert!(!r.ask(27., true, 0.));
        assert!(r.ask(28., true, 0.));
        assert!(r.ask(60., true, 0.));
        r.picture_back(61.);
        r.interrupted(80.);
        assert!(r.ask(80., true, 0.));
        assert!(!r.ask(100., false, 0.));
    }
    #[test]
    fn recovery_rtt_wait() {
        let mut r = Recovery::default();
        r.interrupted(0.);
        assert!(r.ask(0., true, 2000.));
        assert!(!r.ask(7., true, 2000.));
        assert!(r.ask(8., true, 2000.));
    }
}
