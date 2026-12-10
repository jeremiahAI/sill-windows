use anyhow::{Result, ensure};
use std::{collections::HashMap, path::PathBuf};
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Options {
    pub host: Option<String>,
    pub source: Option<String>,
    pub fullscreen: bool,
    pub stats_file: Option<PathBuf>,
    pub dev_self: bool,
}
impl Options {
    pub fn parse(mut flags: HashMap<String, String>) -> Result<Self> {
        let options = Self {
            host: flags.remove("--host"),
            source: flags.remove("--source"),
            fullscreen: flags.remove("--fullscreen").is_some(),
            stats_file: flags.remove("--stats-file").map(Into::into),
            dev_self: crate::discovery::dev_self(flags.remove("--dev-self").is_some()),
        };
        ensure!(
            flags.is_empty(),
            "unknown GUI options {:?}",
            flags.keys().collect::<Vec<_>>()
        );
        Ok(options)
    }
}
impl Options {
    /// Launch flags belong to one stream; only self-visibility persists in Connect.
    pub fn take_request(&mut self) -> Self {
        let request = std::mem::take(self);
        self.dev_self = request.dev_self;
        request
    }
    pub fn incoming(&mut self, mut request: Self) -> Self {
        self.dev_self |= request.dev_self;
        request.dev_self = self.dev_self;
        request
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stream_flags_do_not_leak_and_dev_self_is_sticky() {
        let mut defaults = Options {
            host: Some("first".into()),
            source: Some("window:Untitled".into()),
            fullscreen: true,
            stats_file: Some("out.jsonl".into()),
            dev_self: true,
        };
        let first = defaults.take_request();
        assert!(first.fullscreen && first.source.is_some() && first.stats_file.is_some());
        assert!(defaults.dev_self);
        assert!(
            defaults.host.is_none()
                && defaults.source.is_none()
                && defaults.stats_file.is_none()
                && !defaults.fullscreen
        );
        let next = defaults.incoming(Options {
            host: Some("second".into()),
            ..Default::default()
        });
        assert!(next.dev_self && defaults.dev_self);
        assert!(next.source.is_none() && next.stats_file.is_none() && !next.fullscreen);
        let forwarded = defaults.incoming(first);
        assert!(forwarded.fullscreen);
        assert!(defaults.source.is_none() && defaults.stats_file.is_none() && !defaults.fullscreen);
    }
}
