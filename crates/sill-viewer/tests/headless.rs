//! A real pinned TLS fake host: actual wire video and input, no desktop/session-0 dependency.
use anyhow::Result;
use sill_core::{
    identity::Identity,
    link::{Link, TlsLink},
    wire::{Message, kind},
};
use sill_viewer::{
    hosts::{Endpoint, HostStore, SavedHost},
    keymap::{HostOs, KeyMode},
    session::{self, Options},
    video::{Decoder, Parameters, Rgba},
};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::oneshot};
fn clip() -> Vec<sill_core::annexb::AccessUnit> {
    let bytes = include_bytes!("data/testsrc2.hevc");
    assert!(bytes.len() <= 200 * 1024);
    let mut starts = vec![];
    let mut i = 0;
    while i + 4 < bytes.len() {
        let n = if bytes[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if bytes[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        if (bytes[i + n] >> 1) & 63 == 35 {
            starts.push(i);
        }
        i += n;
    }
    starts.push(bytes.len());
    let mut sets = sill_core::annexb::ParameterSets::default();
    starts
        .windows(2)
        .map(|w| sets.convert(&bytes[w[0]..w[1]]).unwrap())
        .collect()
}
struct FakeDecoder {
    configured: bool,
    frames: usize,
}
impl Decoder for FakeDecoder {
    fn configure(&mut self, _: &Parameters) -> Result<()> {
        self.configured = true;
        Ok(())
    }
    fn decode(&mut self, b: &[u8], _: f64) -> Result<usize> {
        assert!(self.configured);
        assert!(b.starts_with(&[0, 0, 0, 1]));
        self.frames += 1;
        Ok(1)
    }
    fn reset(&mut self) {
        panic!("a lossless idle stream must not reset the decoder");
    }
    fn rgba(&mut self) -> Result<Rgba> {
        Ok(Rgba {
            width: 2,
            height: 2,
            bytes: vec![128; 16],
        })
    }
    fn name(&self) -> &str {
        "test"
    }
    fn adapter(&self) -> &str {
        "test"
    }
}
async fn exercise(decoder: &mut impl Decoder) -> Result<session::Timings> {
    exercise_mode(decoder, false).await
}
#[derive(Default)]
struct LiveObserver {
    catalogs: usize,
    cursors: usize,
    stats: usize,
    last: Option<session::LiveStats>,
}
impl session::Observer for LiveObserver {
    fn event(&mut self, event: session::Event) -> Result<()> {
        match event {
            session::Event::Catalog(_) => self.catalogs += 1,
            session::Event::Cursor(c) => {
                assert_eq!(c.width, 2.);
                self.cursors += 1;
            }
            session::Event::Stats(s) => {
                self.stats += 1;
                self.last = Some(s);
            }
            session::Event::Host(_) => {}
        }
        Ok(())
    }
}
async fn exercise_mode(decoder: &mut impl Decoder, live: bool) -> Result<session::Timings> {
    let h = tempfile::tempdir()?;
    let d = tempfile::tempdir()?;
    let mut host = Identity::load(h.path())?;
    let device = sill_viewer::identity::load(d.path())?;
    host.add_device(&device.fingerprint, "viewer".into(), None)?;
    let expected = device.fingerprint;
    let pin = host.fingerprint;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = Endpoint::parse(&listener.local_addr()?.to_string())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(sill_core::tls::config(&host)?));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let link = TlsLink::new(acceptor.accept(tcp).await?)?;
        assert_eq!(link.peer_key(), expected);
        assert!(host.paired(&link.peer_key()));
        let (mut read, mut write) = link.into_split();
        let hello = Message::read(&mut read, 1 << 20).await?;
        assert_eq!(hello.kind, kind::HELLO);
        let hello: serde_json::Value = serde_json::from_slice(&hello.payload)?;
        assert_eq!(hello["platform"], "windows");
        assert_eq!(hello["keys"], "exact");
        assert_eq!(hello["textFocus"], 1);
        assert_eq!(hello["protocol"], 1);
        let catalog = serde_json::json!({"macName":"Fake Windows host","windows":[{"id":42,"title":"Test Window","appName":"Test","bundleID":"test","width":1280,"height":720}],"active":{"none":{}}});
        Message::json(kind::WINDOW_LIST, &catalog)?
            .write(&mut write)
            .await?;
        // A ping may interleave after Hello, matching Android's immediate timer.
        let mut subscribed = false;
        let mut viewport = false;
        let mut selected = false;
        while !selected {
            let m = Message::read(&mut read, 1 << 20).await?;
            match m.kind {
                kind::PING => {
                    Message::new(kind::PONG, m.payload)
                        .write(&mut write)
                        .await?
                }
                kind::FETCH_MENU => {
                    subscribed = true;
                }
                kind::VIEWPORT => {
                    assert!(subscribed);
                    let v: serde_json::Value = serde_json::from_slice(&m.payload)?;
                    assert_eq!(v["localCursor"], true);
                    assert_eq!(v["fps"], 60);
                    viewport = true;
                }
                kind::SELECT_SOURCE => {
                    assert!(viewport);
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&m.payload)?,
                        serde_json::json!({"window":{"_0":42}})
                    );
                    selected = true;
                }
                _ => panic!("unexpected startup {}", m.kind),
            }
        }
        let info = serde_json::to_vec(
            &serde_json::json!({"v":1,"macID":sill_core::identity::mac_id(&pin),"name":"Verified fake host","issuedAt":sill_core::wire::now(),"remoteAccess":false,"remotePort":7455,"internet":false,"addresses":[],"os":"windows"}),
        )?;
        let signed = sill_core::host_info::sign(&host.private_key, &info)?;
        let (stop, mut stopped) = oneshot::channel();
        let writing = tokio::spawn(async move {
            Message::json(kind::HOST_SETTINGS, &serde_json::json!({"os":"windows"}))?
                .write(&mut write)
                .await?;
            Message::json(kind::MAC_INFO, &signed)?
                .write(&mut write)
                .await?;
            Message::new(222, vec![1, 2, 3]).write(&mut write).await?;
            Message::new(kind::PING, vec![9; 16])
                .write(&mut write)
                .await?;
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
            let cursor = sill_core::payloads::CursorShape {
                hot_x: 0.,
                hot_y: 0.,
                width: 2.,
                height: 2.,
                png: png.into_inner(),
            };
            Message::new(kind::CURSOR_SHAPE, cursor.encode()?)
                .write(&mut write)
                .await?;
            let frames = clip();
            assert_eq!(frames.len(), 120);
            let mut index = 0;
            let mut timer = tokio::time::interval(Duration::from_secs_f64(1. / 60.));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {_= &mut stopped=>break,_=timer.tick()=>{
                    // A real idle pause followed by valid dependent video. Synthetic
                    // capture timestamps also exercise repeated 2 s quiet gaps.
                    if index == 5 { tokio::time::sleep(Duration::from_millis(1100)).await; }
                    let au=&frames[index%frames.len()];index+=1;
                    if let Some(p)=&au.parameters{Message::new(kind::PARAMETER_SETS,p.clone()).write(&mut write).await?;}
                    let mut m=Message::new(kind::FRAME,au.frame.clone());m.timestamp += (index / 5) as f64 * 2.;m.keyframe=au.keyframe;m.write(&mut write).await?;
                }}
            }
            Ok::<_, anyhow::Error>(())
        });
        let mut inputs = vec![];
        let mut live_viewport = false;
        let mut live_source = false;
        let mut stats = false;
        let mut pong = false;
        while let Ok(m) = Message::read(&mut read, 1 << 20).await {
            match m.kind {
                kind::VIEWPORT => {
                    let v: serde_json::Value = serde_json::from_slice(&m.payload)?;
                    assert_eq!(v["width"], 900.);
                    assert_eq!(v["localCursor"], true);
                    live_viewport = true;
                }
                kind::SELECT_SOURCE => {
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&m.payload)?,
                        serde_json::json!({"desktop":{}})
                    );
                    live_source = true;
                }
                kind::KEYFRAME_REQUEST => panic!("idle video must not trigger recovery/backoff"),
                kind::INPUT => {
                    inputs.push(serde_json::from_slice::<serde_json::Value>(&m.payload)?)
                }
                kind::CLIENT_STATS => {
                    let v: serde_json::Value = serde_json::from_slice(&m.payload)?;
                    assert!(v["fps"].as_i64().unwrap() > 0);
                    assert!(v.get("audioLate").is_none());
                    stats = true;
                }
                kind::PONG => {
                    assert_eq!(m.payload, vec![9; 16]);
                    pong = true;
                }
                _ => {}
            }
        }
        let _ = stop.send(());
        let _ = writing.await?;
        assert!(stats && pong);
        if live {
            assert!(live_viewport && live_source);
        }
        assert!(
            inputs
                .iter()
                .any(|e| e["key"]["hidUsage"] == 76 && e["key"]["modifiers"] == 786432)
        );
        assert!(
            inputs
                .iter()
                .any(|e| e["key"]["hidUsage"] == 6 && e["key"]["modifiers"] == 262144)
        );
        assert!(inputs.iter().any(|e| e["pointer"]["_0"] == "rightDown"));
        Ok::<_, anyhow::Error>(inputs.len())
    });
    let mut saved = SavedHost {
        id: sill_core::identity::encode(&pin),
        name: "Before".into(),
        addresses: vec![endpoint.clone()],
        port: endpoint.port,
        os: HostOs::Mac,
        platform: None,
        key_mode: KeyMode::MacShortcuts,
        recognition_key: None,
        info_issued_at: 0.,
        last_connected: None,
        last_worked: Some(endpoint.clone()),
        discovered: vec![],
    };
    let store = HostStore::new(d.path());
    store.upsert(saved.clone())?;
    // Pair store + production racing connector + production session runner.
    let start = std::time::Instant::now();
    let (link, _) = session::connect(&device, &[endpoint], pin).await?;
    let connect_ms = start.elapsed().as_secs_f64() * 1000.;
    let snapshot = d.path().join("during.png");
    let script = serde_json::from_value(serde_json::json!([
        {"wait_ms":1100},{"move":[0.2,0.3]},{"click":[0.4,0.5],"button":"right"},{"scroll":{"dx":0.01,"dy":-0.02}},
        {"keys":"ctrl+c"},{"text":"Hello!"},{"cad":true},{"png":snapshot.to_str().unwrap()}
    ]))?;
    let (link, initial_messages) = if live {
        let prepared = session::prepare(link).await?;
        (prepared.link, prepared.messages)
    } else {
        (link, vec![])
    };
    let options = Options {
        initial_messages,
        frames: 10,
        source: "window:test".into(),
        png: Some(d.path().join("first.png")),
        script,
        ..Default::default()
    };
    let mut observer = LiveObserver::default();
    let timings = if live {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let driving = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.send(session::Command::Viewport(sill_core::payloads::Viewport {
                width: 900.,
                height: 700.,
                local_cursor: Some(true),
                ..Default::default()
            }))
            .unwrap();
            tx.send(session::Command::Source(
                sill_core::payloads::StreamSource::Desktop {},
            ))
            .unwrap();
            tx.send(session::Command::KeyMode(KeyMode::Exact)).unwrap();
            let mut xy = [0.5, 0.5];
            for step in options.script {
                match step {
                    sill_viewer::input::Step::Wait { wait_ms } => {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await
                    }
                    sill_viewer::input::Step::Png { .. } => {}
                    _ => {
                        for e in step
                            .events(&mut xy, HostOs::Windows, KeyMode::Exact)
                            .unwrap()
                        {
                            tx.send(session::Command::Input(e)).unwrap();
                        }
                    }
                }
            }
            // A second stats sample observes the last key event and changed saved policy.
            tokio::time::sleep(Duration::from_millis(800)).await;
            tx.send(session::Command::Disconnect).unwrap();
        });
        let options = Options {
            initial_messages: options.initial_messages,
            source: "window:test".into(),
            ..Default::default()
        };
        let t = tokio::time::timeout(
            Duration::from_secs(15),
            session::run_interactive(
                link,
                &mut saved,
                Some(&store),
                options,
                decoder,
                session::Interactive {
                    commands: rx,
                    observer: &mut observer,
                },
            ),
        )
        .await??;
        driving.await?;
        assert_eq!(observer.catalogs, 1);
        assert_eq!(observer.cursors, 1);
        assert!(observer.stats >= 2);
        let last = observer.last.unwrap();
        assert_eq!(last.key_map, KeyMode::Exact);
        assert_eq!(last.host_os, HostOs::Windows);
        assert!(last.last_key_event.is_some());
        assert_eq!(store.load()?[0].key_mode, KeyMode::Exact);
        t
    } else {
        tokio::time::timeout(
            Duration::from_secs(15),
            session::run(link, &mut saved, Some(&store), options, decoder, connect_ms),
        )
        .await??
    };
    assert!(
        timings.frames_decoded > 20,
        "frames must keep decoding after the idle pause and during script wait"
    );
    assert_eq!(saved.os, HostOs::Windows);
    assert_eq!(saved.name, "Verified fake host");
    if !live {
        let png = image::open(&snapshot)?.to_rgba8();
        assert!(png.width() > 0);
    }
    assert!(server.await?? > 10);
    println!("HEADLESS {}", serde_json::to_string(&timings)?);
    Ok(timings)
}
#[tokio::test]
async fn portable_session_tls_script_and_stats() -> Result<()> {
    exercise(&mut FakeDecoder {
        configured: false,
        frames: 0,
    })
    .await?;
    Ok(())
}
#[cfg(windows)]
#[tokio::test]
async fn headless_hevc_software() -> Result<()> {
    sill_viewer::runtime::use_cargo_profile_dir_for_tests();
    let mut d = sill_viewer::decode::HevcDecoder::new(sill_viewer::decode::Mode::Sw)?;
    let t = exercise(&mut d).await?;
    assert_eq!(t.decoder, "software");
    assert_eq!(d.latest_frame().unwrap().size(), (1280, 720));
    let f = d.latest_frame().unwrap();
    assert!(f.texture().is_none());
    assert_eq!(f.nv12()?.len(), 1280 * 720 * 3 / 2);
    Ok(())
}
#[cfg(windows)]
#[tokio::test]
async fn headless_hevc_d3d11va() -> Result<()> {
    sill_viewer::runtime::use_cargo_profile_dir_for_tests();
    let mut d = sill_viewer::decode::HevcDecoder::new(sill_viewer::decode::Mode::Hw)?;
    let t = exercise(&mut d).await?;
    assert_eq!(t.decoder, "d3d11va");
    let frame = d.latest_frame().unwrap();
    assert_eq!(frame.size(), (1280, 720));
    assert!(frame.texture().is_some());
    Ok(())
}

#[tokio::test]
async fn interactive_tls_controls_cursor_stats_and_ordered_disconnect() -> Result<()> {
    exercise_mode(
        &mut FakeDecoder {
            configured: false,
            frames: 0,
        },
        true,
    )
    .await?;
    Ok(())
}

// No listening socket: exercise the GUI's prepared-message handoff even when
// loopback networking is prohibited by the sandbox.
#[tokio::test]
async fn interactive_startup_reports_ignored_pick_without_resending_over_in_memory_tls()
-> Result<()> {
    for (preflight, missing) in [(false, false), (true, false), (true, true)] {
        tokio::time::timeout(Duration::from_secs(20), async {
            let h = tempfile::tempdir()?;
            let d = tempfile::tempdir()?;
            let host = Identity::load(h.path())?;
            let device = Identity::load(d.path())?;
            let pin = host.fingerprint;
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(sill_core::tls::config(&host)?));
            let connector = tokio_rustls::TlsConnector::from(Arc::new(
                sill_core::tls::client_config(&device, pin, "sill/1")?,
            ));
            let (server_io, client_io) = tokio::io::duplex(64 * 1024);
            let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
            let server = tokio::spawn(async move {
                let mut link = TlsLink::new(acceptor.accept(server_io).await?)?;
                assert_eq!(link.receive().await?.kind, kind::HELLO);
                let catalog = serde_json::json!({"windows":[{"id":42,"title":"Untitled document"}],"active":{"none":{}}});
                link.send(kind::HOST_SETTINGS, br#"{"os":"macos"}"#, sill_core::link::Lane::Control).await?;
                link.send(kind::WINDOW_LIST, &serde_json::to_vec(&catalog)?, sill_core::link::Lane::Control).await?;
                if missing {
                    while let Ok(m) = link.receive().await {
                        assert!(!matches!(m.kind, kind::FETCH_MENU | kind::VIEWPORT | kind::SELECT_SOURCE));
                    }
                    return Ok::<_, anyhow::Error>(());
                }
                let mut picks = 0;
                let mut viewport = false;
                loop {
                    let Ok(m) = link.receive().await else {
                        assert_eq!(picks, 1);
                        return Ok::<_, anyhow::Error>(());
                    };
                    match m.kind {
                        kind::HELLO => panic!("prepared GUI session sent a second Hello"),
                        kind::VIEWPORT => viewport = true,
                        kind::SELECT_SOURCE => {
                            assert!(viewport);
                            assert_eq!(serde_json::from_slice::<serde_json::Value>(&m.payload)?, serde_json::json!({"window":{"_0":42}}));
                            picks += 1;
                            assert_eq!(picks, 1, "source selection must not be re-sent");
                            // A fresh catalog while the host is switching must
                            // not replace or re-send the pending selection.
                            link.send(kind::WINDOW_LIST, &serde_json::to_vec(&catalog)?, sill_core::link::Lane::Control).await?;
                        }
                        kind::PING => link.send(kind::PONG, &m.payload, sill_core::link::Lane::Control).await?,
                        _ => {}
                    }
                }
            });
            let mut link = TlsLink::new(connector.connect("sill".try_into()?, client_io).await?)?;
            let mut initial_messages = vec![];
            if preflight {
                link.send(kind::HELLO, b"{}", sill_core::link::Lane::Control).await?;
                loop {
                    let m = link.receive().await?;
                    let last = m.kind == kind::WINDOW_LIST;
                    initial_messages.push(m);
                    if last { break; }
                }
            }
            let mut saved: SavedHost = serde_json::from_value(serde_json::json!({
                "id":sill_core::identity::encode(&pin), "name":"Fake Mac", "addresses":[], "port":7455
            }))?;
            let mut observer = LiveObserver::default();
            let result = session::run_interactive(
                link, &mut saved, None,
                Options { source: if missing { "window:missing" } else { "window:Untitled" }.into(), initial_messages, ..Default::default() },
                &mut FakeDecoder { configured: false, frames: 0 },
                session::Interactive { commands: receiver, observer: &mut observer },
            ).await;
            if missing {
                let reason = format!("{:#}", result.unwrap_err());
                assert!(reason.contains("window:missing") && reason.contains("no window matches"));
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "source selection Window { id: 42 } produced no video within 15 s"
                );
                assert_eq!(observer.catalogs, 2);
            }
            drop(commands);
            server.await??;
            Ok::<_, anyhow::Error>(())
        }).await??;
    }
    Ok(())
}

#[tokio::test]
async fn address_preflight_reports_pairing_before_opening_a_stream() -> Result<()> {
    let d = tempfile::tempdir()?;
    let h = tempfile::tempdir()?;
    let device = Identity::load(d.path())?;
    let host = Identity::load(h.path())?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = Endpoint::parse(&listener.local_addr()?.to_string())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(sill_core::tls::config(&host)?));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let mut link = TlsLink::new(acceptor.accept(tcp).await?)?;
        // Unknown SPKI must close before Hello, stream request or input.
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), link.receive())
                .await?
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    });
    let store = HostStore::new(d.path());
    let error = match sill_viewer::pair::plain(&device, &endpoint, &store).await {
        Ok(_) => panic!("unknown SPKI accepted"),
        Err(e) => e,
    };
    assert!(error.is::<session::PairingNeeded>());
    assert_eq!(
        error.to_string(),
        "This device needs its pairing code the first time."
    );
    assert!(store.load()?.is_empty());
    server.await??;
    Ok(())
}

#[tokio::test]
async fn no_code_new_route_preserves_saved_identity_and_metadata() -> Result<()> {
    let d = tempfile::tempdir()?;
    let h = tempfile::tempdir()?;
    let device = Identity::load(d.path())?;
    let host = Identity::load(h.path())?;
    let store = HostStore::new(d.path());
    let saved: sill_viewer::hosts::SavedHost = serde_json::from_value(serde_json::json!({
        "id":sill_core::identity::encode(&host.fingerprint), "name":"Work Mac", "addresses":[{"host":"192.168.1.10","port":7455}], "port":7455,
        "recognitionKey":sill_core::identity::encode(&[5;32]), "keyMode":"exact", "infoIssuedAt":1234.0
    }))?;
    store.upsert(saved.clone())?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = Endpoint::parse(&listener.local_addr()?.to_string())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(sill_core::tls::config(&host)?));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let mut link = TlsLink::new(acceptor.accept(tcp).await?)?;
        assert_eq!(link.receive().await?.kind, kind::HELLO);
        link.send(
            kind::GOODBYE,
            br#"{"reason":"removed"}"#,
            sill_core::link::Lane::Control,
        )
        .await?;
        link.close().await
    });
    let (updated, link) = sill_viewer::pair::plain(&device, &endpoint, &store).await?;
    assert_eq!(updated.name, saved.name);
    assert_eq!(updated.recognition_key, saved.recognition_key);
    assert_eq!(updated.key_mode, saved.key_mode);
    assert_eq!(updated.info_issued_at, saved.info_issued_at);
    assert!(updated.addresses.contains(&endpoint));
    assert!(updated.addresses.contains(&saved.addresses[0]));
    assert!(matches!(session::prepare(link).await, Err(e) if e.is::<session::PairingNeeded>()));
    assert_eq!(store.load()?[0].addresses, saved.addresses); // no unauthenticated write
    server.await??;
    Ok(())
}
