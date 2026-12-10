mod viewer_cli;
use anyhow::{Context, Result, ensure};
use sill_windows::{
    identity,
    session::{self, Host},
};
use std::{
    fs,
    io::{self, Write},
    sync::Arc,
    time::{Duration, SystemTime},
};
struct LogWriter {
    file: Arc<std::sync::Mutex<fs::File>>,
}
impl Write for LogWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(b);
        self.file.lock().unwrap().write_all(b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        self.file.lock().unwrap().flush()
    }
}
fn logging(directory: &std::path::Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    let file = Arc::new(std::sync::Mutex::new(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("host.log"))?,
    ));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "sill_windows=info".into()),
        )
        .with_writer(move || LogWriter { file: file.clone() })
        .init();
    Ok(())
}
fn computer_name() -> String {
    #[cfg(windows)]
    unsafe {
        use windows::{Win32::System::SystemInformation::*, core::PWSTR};
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        if GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            Some(PWSTR(name.as_mut_ptr())),
            &mut len,
        )
        .is_ok()
        {
            return String::from_utf16_lossy(&name[..len as usize]).to_lowercase();
        }
    }
    "windows-pc".into()
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|a| matches!(a.as_str(), "view" | "viewer"))
    {
        return viewer_cli::run(args).await;
    }
    if args.first().is_some_and(|a| a == "--selftest-protocol") {
        selftest()?;
        println!("Protocol self-test passed");
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--help" || a == "-h") {
        println!(
            "sill-windows [run [--pair] [--no-tray] | pair | devices | revoke <name-or-fingerprint-prefix> | install [--from-msi] | uninstall [--purge] | view [--host addr|name|id] [--source ...] [--fullscreen] [--stats-file path] [--dev-self] | viewer test|drive|list|pair ... | --selftest-protocol]"
        );
        return Ok(());
    }
    #[cfg(windows)]
    if args.first().is_some_and(|a| a == "audio-probe") {
        let pid: u32 = args
            .get(1)
            .context("Usage: sill-windows audio-probe <pid>")?
            .parse()?;
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(io::stderr)
            .init();
        sill_windows::audio_capture::probe(pid)?;
        return Ok(());
    }
    #[cfg(windows)]
    match args.first().map(String::as_str) {
        Some("service") => return sill_windows::service::run(),
        Some("secure-helper") => {
            return tokio::task::spawn_blocking(sill_windows::secure::helper).await?;
        }
        Some("install") | Some("uninstall") => {
            let uninstall = args[0] == "uninstall";
            ensure!(
                args.iter()
                    .skip(1)
                    .all(|s| s == "--from-msi" || (uninstall && s == "--purge")),
                "Unknown install/uninstall option"
            );
            return sill_windows::install::execute(uninstall, args.iter().any(|a| a == "--purge"));
        }
        _ => {}
    }
    let directory = identity::default_directory()?;
    logging(&directory)?;
    let mut id = identity::load(&directory)?;
    let command = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .map_or("run", String::as_str);
    match command {
        "devices" => {
            if id.devices.is_empty() {
                println!("No paired devices");
            }
            for d in &id.devices {
                println!(
                    "{}  {}  {}  pairedAt={}",
                    d.fingerprint,
                    d.name,
                    d.model.as_deref().unwrap_or(""),
                    d.paired_at
                );
            }
        }
        "revoke" => {
            let query = args
                .get(1)
                .context("Usage: sill-windows revoke <name-or-fingerprint-prefix>")?;
            ensure!(!query.is_empty(), "empty device selector");
            let matches: Vec<_> = id
                .devices
                .iter()
                .filter(|d| d.name.eq_ignore_ascii_case(query) || d.fingerprint.starts_with(query))
                .map(|d| d.fingerprint.clone())
                .collect();
            ensure!(
                matches.len() == 1,
                "selector matches {} devices; use a longer fingerprint prefix",
                matches.len()
            );
            id.devices.retain(|d| d.fingerprint != matches[0]);
            id.save_devices()?;
            println!("Revoked {}", matches[0]);
        }
        "run" | "pair" => {
            #[cfg(windows)]
            unsafe {
                let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                    windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                );
            }
            if command == "pair"
                && tokio::net::TcpStream::connect("127.0.0.1:7455")
                    .await
                    .is_ok()
            {
                let response = directory.join("pairing.dat");
                let _ = fs::remove_file(&response);
                let started = SystemTime::now();
                fs::write(directory.join("pair.request"), b"open")?;
                for _ in 0..300 {
                    if response.exists() && fs::metadata(&response)?.modified()? >= started {
                        println!("{}", String::from_utf8(identity::read_secret(&response)?)?);
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                anyhow::bail!("Running host did not answer pairing request; see host.log");
            }
            let host = Host::new(id, computer_name());
            if command == "pair" || args.iter().any(|a| a == "--pair") {
                session::write_pairing_response(&host)?;
            }
            #[cfg(windows)]
            let _console = sill_windows::tray::ConsoleHandler::register(&host)?;
            #[cfg(windows)]
            let workers = {
                let (input, input_worker) = sill_windows::input::InputThread::new(host.clone())?;
                host.input.set(input).ok();
                sill_windows::displays::refresh();
                let (feature_tx, features) = sill_windows::features::start(host.clone());
                host.features.set(feature_tx).ok();
                let (clipboard_tx, clipboard) =
                    sill_windows::clipboard_windows::start(host.clone());
                host.clipboard.set(clipboard_tx).ok();
                let mut workers = vec![
                    sill_windows::session_lock::start(host.clone()),
                    sill_windows::secure::start(host.clone()),
                    input_worker,
                    sill_windows::catalog::start(host.clone()),
                    sill_windows::encoder::start(host.clone()),
                    sill_windows::audio_capture::start(host.clone()),
                    features,
                    clipboard,
                    sill_windows::cursor::start(host.clone()),
                    sill_windows::pointer::start(host.clone()),
                    sill_windows::text_focus::start(host.clone()),
                    sill_windows::features::addresses(host.clone()),
                ];
                // A hidden top-level window receives WM_ENDSESSION even when
                // the visible tray icon is disabled.
                workers.push(sill_windows::tray::start(
                    host.clone(),
                    !args.iter().any(|a| a == "--no-tray"),
                ));
                workers
            };
            let result = session::listen(host.clone()).await;
            host.shutdown
                .store(true, std::sync::atomic::Ordering::Release);
            #[cfg(windows)]
            if let Some(input) = host.input.get() {
                input.stop();
            }
            #[cfg(windows)]
            for worker in workers {
                let _ = worker.join();
            }
            result?;
        }
        _ => anyhow::bail!("Unknown command {command}; use --help"),
    }
    Ok(())
}
fn selftest() -> Result<()> {
    use sha2::{Digest, Sha256};
    use sill_windows::{pairing, payloads::StreamSource};
    ensure!(
        identity::mac_id(&Sha256::digest(b"example").into()) == "A3C5HR4RBV67YR21",
        "macID"
    );
    ensure!(pairing::normalize("482913557208").is_some(), "Damm");
    ensure!(
        pairing::recognition_tag(&[0x11; 32], &[0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6])
            == "oaKjpKWmL4V47Ctm",
        "recognition tag"
    );
    let host = Sha256::digest(b"mac").into();
    let device = Sha256::digest(b"device").into();
    let key = pairing::code_key("482913557208", &host);
    ensure!(
        identity::encode(&pairing::proof(&key, &host, &device, true))
            == "dk7PZj4vHsAxj--1u9Vg7ehSn8a1tWc0RCG46YpFVO8",
        "proof"
    );
    ensure!(
        serde_json::to_string(&StreamSource::Desktop {})? == r#"{"desktop":{}}"#,
        "Swift enum"
    );
    Ok(())
}
