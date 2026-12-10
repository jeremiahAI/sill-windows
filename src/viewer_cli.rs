use anyhow::{Context, Result, bail, ensure};
use sill_viewer::{
    discovery,
    hosts::{Endpoint, HostStore},
    identity, session,
};
use std::{collections::HashMap, time::Duration};
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<(String, HashMap<String, String>)> {
    let mut args = args.into_iter();
    let route = args.next().context("expected view or viewer")?;
    let command = match route.as_str() {
        "view" => "gui".to_owned(),
        "viewer" => args
            .next()
            .context("expected viewer test|drive|list|pair")?,
        _ => bail!("expected view or viewer"),
    };
    ensure!(
        matches!(
            command.as_str(),
            "gui" | "test" | "drive" | "list" | "pair" | "help" | "--help" | "-h"
        ),
        "unknown viewer command {command}"
    );
    let mut flags = HashMap::new();
    if matches!(command.as_str(), "help" | "--help" | "-h") {
        return Ok(("help".into(), flags));
    }
    while let Some(key) = args.next() {
        if matches!(key.as_str(), "--help" | "-h") {
            return Ok(("help".into(), HashMap::new()));
        }
        ensure!(key.starts_with("--"), "expected --option");
        let value = if matches!(key.as_str(), "--json" | "--dev-self" | "--fullscreen") {
            "true".into()
        } else {
            args.next()
                .with_context(|| format!("missing value for {key}"))?
        };
        ensure!(
            flags.insert(key.clone(), value).is_none(),
            "duplicate option {key}"
        );
    }
    Ok((command, flags))
}
pub async fn run(args: Vec<String>) -> Result<()> {
    let (command, mut flags) = parse(args)?;
    #[cfg(windows)]
    if matches!(command.as_str(), "gui" | "test" | "drive") {
        sill_viewer::instance::require_unelevated()?;
        sill_viewer::runtime::initialize()?;
    }
    if matches!(command.as_str(), "gui" | "drive") {
        #[cfg(windows)]
        {
            logging()?;
            return if command == "gui" {
                sill_viewer::gui::run(sill_viewer::gui::Options::parse(flags)?)
            } else {
                sill_viewer::gui::drive::run(flags)
            };
        }
        #[cfg(not(windows))]
        bail!("the interactive viewer and input driver run on Windows");
    }
    if matches!(command.as_str(), "--help" | "help") {
        println!(
            "sill-windows view [--host <addr|name|id>] [--source desktop|window:<title>] [--fullscreen] [--stats-file path] [--dev-self]\nsill-windows viewer drive --script input.json [--title <prefix>]\nsill-windows viewer list [--seconds 3] [--dev-self]\nsill-windows viewer pair --host <addr> --code <12 digits>\nsill-windows viewer test --host <addr|name|id> [--frames 120] [--fps 60|120] [--source desktop|window:<title>] [--png out.png] [--script input.json] [--decoder auto|hw|sw] [--width 1280 --height 720] [--json]"
        );
        return Ok(());
    }
    let directory = identity::default_directory()?;
    let store = HostStore::new(&directory);
    match command.as_str() {
        "list" => {
            let seconds: f64 = flags
                .remove("--seconds")
                .unwrap_or_else(|| "3".into())
                .parse()?;
            ensure!(
                seconds.is_finite() && (0. ..=60.).contains(&seconds),
                "seconds must be 0..60"
            );
            let show = discovery::dev_self(flags.remove("--dev-self").is_some());
            ensure!(
                flags.is_empty(),
                "unknown options {:?}",
                flags.keys().collect::<Vec<_>>()
            );
            let found = tokio::task::spawn_blocking(move || {
                discovery::browse(Duration::from_secs_f64(seconds))
            })
            .await??;
            for row in discovery::merge(
                &store.load()?,
                &found,
                None,
                &discovery::local_addresses(),
                show,
            ) {
                println!(
                    "{}\t{}\t{:?}\t{}\t{:?}",
                    row.id.as_deref().map(|s| &s[..8]).unwrap_or("unpaired"),
                    row.name,
                    row.os,
                    row.addresses
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    row.door
                );
            }
        }
        "pair" => {
            let endpoint = Endpoint::parse(&flags.remove("--host").context("--host required")?)?;
            let code = flags.remove("--code").context("--code required")?;
            ensure!(
                flags.is_empty(),
                "unknown options {:?}",
                flags.keys().collect::<Vec<_>>()
            );
            let id = identity::load(&directory)?;
            let host = sill_viewer::pair::by_code(&id, &endpoint, &code, &store).await?;
            println!("Paired {} ({})", host.name, &host.id[..8]);
        }
        "test" => {
            let requested = flags.remove("--host").context("--host required")?;
            let mut options = session::Options::default();
            if let Some(n) = flags.remove("--frames") {
                options.frames = n.parse()?;
            }
            if let Some(n) = flags.remove("--fps") {
                options.fps = n.parse()?;
            }
            if let Some(n) = flags.remove("--width") {
                options.width = n.parse()?;
            }
            if let Some(n) = flags.remove("--height") {
                options.height = n.parse()?;
            }
            if let Some(s) = flags.remove("--source") {
                options.source = s;
            }
            options.png = flags.remove("--png").map(Into::into);
            if let Some(path) = flags.remove("--script") {
                options.script = serde_json::from_slice(&std::fs::read(path)?)?;
            }
            let mode = flags.remove("--decoder").unwrap_or_else(|| "auto".into());
            ensure!(
                matches!(mode.as_str(), "auto" | "hw" | "sw"),
                "decoder must be auto|hw|sw"
            );
            let json = flags.remove("--json").is_some();
            ensure!(
                flags.is_empty(),
                "unknown options {:?}",
                flags.keys().collect::<Vec<_>>()
            );
            run_test(&store, &directory, &requested, options, &mode, json).await?;
        }
        _ => bail!("unknown subcommand {command}; use --help"),
    }
    Ok(())
}
#[cfg(windows)]
async fn run_test(
    store: &HostStore,
    directory: &std::path::Path,
    requested: &str,
    options: session::Options,
    mode: &str,
    json: bool,
) -> Result<()> {
    let found = tokio::task::spawn_blocking(|| discovery::browse(Duration::from_secs(1)))
        .await?
        .unwrap_or_default();
    let mut host = store.resolve_discovered(requested, &found)?;
    let id = identity::load(directory)?;
    let mut endpoints = host.endpoints();
    // Bonjour is a routing hint only; every attempted route still pins this saved host.
    {
        for row in discovery::merge(&[host.clone()], &found, None, &[], true) {
            if row.id.as_deref() == Some(&host.id) {
                endpoints = row.addresses;
                break;
            }
        }
    }
    if let Ok(e) = Endpoint::parse(requested)
        && host.addresses.contains(&e)
    {
        endpoints.retain(|a| a != &e);
        endpoints.insert(0, e);
    }
    let mut decoder = sill_viewer::decode::HevcDecoder::new(mode.parse()?)?;
    let start = std::time::Instant::now();
    let (link, endpoint) = session::connect(&id, &endpoints, host.pin()?).await?;
    let connect_ms = start.elapsed().as_secs_f64() * 1000.;
    host.last_worked = Some(endpoint);
    let timings = session::run(
        link,
        &mut host,
        Some(store),
        options,
        &mut decoder,
        connect_ms,
    )
    .await?;
    if json {
        println!("{}", serde_json::to_string(&timings)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&timings)?);
    }
    Ok(())
}
#[cfg(not(windows))]
async fn run_test(
    _: &HostStore,
    _: &std::path::Path,
    _: &str,
    _: session::Options,
    _: &str,
    _: bool,
) -> Result<()> {
    bail!("headless decoding runs on Windows; portable protocol tests run on this platform")
}

#[cfg(windows)]
fn logging() -> Result<()> {
    let directory = identity::default_directory()?;
    std::fs::create_dir_all(&directory)?;
    let file = std::sync::Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("viewer.log"))?,
    );
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SILL_VIEWER_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_writer(file)
        .try_init()
        .map_err(|e| anyhow::anyhow!("initialize logging: {e}"))?;
    std::panic::set_hook(Box::new(|info| tracing::error!("panic: {info}")));
    tracing::info!("Sill Viewer {} started", env!("CARGO_PKG_VERSION"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parsed(s: &[&str]) -> Result<(String, HashMap<String, String>)> {
        parse(s.iter().map(|s| s.to_string()))
    }
    #[test]
    fn unified_routes_and_harness_flags() {
        assert_eq!(parsed(&["view"]).unwrap().0, "gui");
        let (_, flags) = parsed(&[
            "view",
            "--host",
            "Work Mac",
            "--source",
            "window:Untitled",
            "--fullscreen",
            "--stats-file",
            "out.jsonl",
        ])
        .unwrap();
        assert_eq!(flags["--host"], "Work Mac");
        assert_eq!(flags["--fullscreen"], "true");
        for command in ["test", "drive", "list", "pair"] {
            assert_eq!(
                parsed(&["viewer", command, "--host", "my-pc"]).unwrap().0,
                command
            );
        }
        let (_, flags) = parsed(&[
            "viewer",
            "test",
            "--json",
            "--frames",
            "120",
            "--decoder",
            "sw",
        ])
        .unwrap();
        assert_eq!(flags["--json"], "true");
        for invalid in [
            vec!["viewer"],
            vec!["viewer", "other"],
            vec!["view", "--host"],
            vec!["view", "--fullscreen", "--fullscreen"],
            vec!["view", "my-pc"],
        ] {
            assert!(parsed(&invalid).is_err());
        }
    }
}

#[cfg(test)]
mod regression_tests {
    #[test]
    fn help_is_immediate_and_values_can_start_with_dashes() {
        for args in [
            vec!["view", "--help", "--host"],
            vec!["view", "-h"],
            vec!["viewer", "-h"],
        ] {
            assert_eq!(
                super::parse(args.into_iter().map(String::from)).unwrap().0,
                "help"
            );
        }
        for flag in ["--title", "--host", "--script", "--source"] {
            assert_eq!(
                super::parse(["view", flag, "--value"].into_iter().map(String::from))
                    .unwrap()
                    .1[flag],
                "--value"
            );
        }
    }
}
