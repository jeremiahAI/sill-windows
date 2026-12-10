use crate::{
    hosts::{Endpoint, HostStore, SavedHost},
    input::Step,
    video::{Decoder, Parameters, Recovery},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sill_core::{
    identity::Identity,
    link::{Link, TlsLink},
    payloads::{CursorShape, Hello, StreamSource, Viewport},
    wire::{self, Message, kind},
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

#[derive(Debug)]
pub struct PairingNeeded;
impl std::fmt::Display for PairingNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This device needs its pairing code the first time.")
    }
}
impl std::error::Error for PairingNeeded {}
pub fn goodbye(reason: &str, message: &str) -> anyhow::Error {
    if matches!(reason, "removed" | "pairing" | "unpaired") {
        PairingNeeded.into()
    } else {
        anyhow::anyhow!("host goodbye: {reason} {message}")
    }
}
pub struct Options {
    pub frames: u64,
    pub fps: u32,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub source: String,
    pub png: Option<PathBuf>,
    pub script: Vec<Step>,
    /// Already received during the address-sheet handshake; replay before socket reads.
    pub initial_messages: Vec<Message>,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            frames: 120,
            fps: 60,
            width: 1280.,
            height: 720.,
            scale: 1.,
            source: "desktop".into(),
            png: None,
            script: vec![],
            initial_messages: vec![],
        }
    }
}
#[derive(Debug, Default, Serialize)]
pub struct Timings {
    pub connect_tls_ms: f64,
    pub hello_first_frame_ms: Option<f64>,
    pub first_keyframe_ms: Option<f64>,
    pub decode_ms_p50: f64,
    pub decode_ms_p95: f64,
    pub decode_ms_max: f64,
    pub frames_received: u64,
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    pub achieved_fps: f64,
    pub decoder: String,
    pub adapter: String,
}
fn percentile(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    if v.is_empty() {
        0.
    } else {
        v[((v.len() - 1) as f64 * q).ceil() as usize]
    }
}
fn sample(v: &mut Vec<i32>) -> (i32, i32) {
    v.sort_unstable();
    let pair = if v.is_empty() {
        (-1, -1)
    } else {
        (v[v.len() / 2], *v.last().unwrap())
    };
    v.clear();
    pair
}
fn source(catalog: &serde_json::Value, wanted: &str) -> Result<StreamSource> {
    if wanted == "desktop" {
        return Ok(StreamSource::Desktop {});
    }
    let title = wanted
        .strip_prefix("window:")
        .filter(|s| !s.is_empty())
        .context("source must be desktop or window:<title substring>")?
        .to_lowercase();
    let windows = catalog["windows"]
        .as_array()
        .context("catalog has no windows")?;
    let w = windows
        .iter()
        .find(|w| {
            w["title"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains(&title)
        })
        .context("no window matches requested title")?;
    Ok(StreamSource::Window {
        id: u32::try_from(w["id"].as_u64().context("invalid window id")?)?,
    })
}
/// Reset the silence deadline after EVERY successful read, including partial payloads.
async fn read_live(
    r: &mut (impl AsyncRead + Unpin),
    buf: &mut [u8],
    rtt: &AtomicU64,
) -> Result<()> {
    let mut off = 0;
    while off < buf.len() {
        let end = (off + 256 * 1024).min(buf.len());
        let n = tokio::time::timeout(
            Duration::from_millis(6000.max(4 * rtt.load(Ordering::Relaxed))),
            r.read(&mut buf[off..end]),
        )
        .await
        .context("connection silent")??;
        ensure!(n != 0, "host closed connection");
        off += n;
    }
    Ok(())
}
async fn read_message(r: &mut (impl AsyncRead + Unpin), rtt: &AtomicU64) -> Result<Message> {
    let mut h = [0; wire::HEADER_LEN];
    read_live(r, &mut h, rtt).await?;
    let n = u32::from_be_bytes(h[10..14].try_into()?) as usize;
    let cap = if h[0] == kind::FRAME {
        32 << 20
    } else {
        4 << 20
    };
    ensure!(n <= cap, "host payload exceeds cap");
    let mut payload = vec![0; n];
    read_live(r, &mut payload, rtt).await?;
    Ok(Message {
        video: None,
        kind: h[0],
        timestamp: f64::from_be_bytes(h[1..9].try_into()?),
        keyframe: h[9] == 1,
        payload,
    })
}
struct Tasks(Vec<tokio::task::JoinHandle<Result<()>>>);
impl Drop for Tasks {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}
struct Outgoing {
    message: Message,
    written: Option<oneshot::Sender<std::result::Result<(), String>>>,
}
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
async fn enqueue(tx: &mpsc::Sender<Outgoing>, outgoing: Outgoing) -> Result<()> {
    ensure!(
        outgoing.message.payload.len() <= wire::CLIENT_CAP,
        "client payload exceeds cap"
    );
    tokio::time::timeout(WRITE_TIMEOUT, tx.send(outgoing))
        .await
        .context("session writer queue stalled for 5 s")?
        .context("session writer stopped")
}
async fn send(tx: &mpsc::Sender<Outgoing>, message: Message) -> Result<()> {
    enqueue(
        tx,
        Outgoing {
            message,
            written: None,
        },
    )
    .await
}
async fn select_source(tx: &mpsc::Sender<Outgoing>, selected: StreamSource) -> Result<()> {
    let (written, done) = oneshot::channel();
    enqueue(
        tx,
        Outgoing {
            message: Message::json(kind::SELECT_SOURCE, &selected)?,
            written: Some(written),
        },
    )
    .await
    .context("could not queue source selection")?;
    tokio::time::timeout(WRITE_TIMEOUT, done)
        .await
        .context("source selection was not written within 5 s")?
        .context("session writer stopped before writing source selection")?
        .map_err(|reason| anyhow::anyhow!("source selection write failed: {reason}"))?;
    tracing::info!(?selected, "source selection written");
    Ok(())
}

/// Wait for the host's first video after a confirmed selection write. Re-sending
/// the selection can restart virtual-display creation and window movement on macOS.
struct StartupSelection {
    selected: StreamSource,
    began: Instant,
    video_received: bool,
}
impl StartupSelection {
    fn new(selected: StreamSource) -> Self {
        Self {
            selected,
            began: Instant::now(),
            video_received: matches!(selected, StreamSource::None {}),
        }
    }
    fn check_deadline(&self, elapsed: Duration) -> Result<()> {
        ensure!(
            self.video_received || elapsed < Duration::from_secs(15),
            "source selection {:?} produced no video within 15 s",
            self.selected
        );
        Ok(())
    }
}

/// Try saved routes 1s apart, immediately advancing on failure, with a 20s overall cap.
pub async fn connect(
    id: &Identity,
    endpoints: &[Endpoint],
    pin: [u8; 32],
) -> Result<(TlsLink<tokio::net::TcpStream>, Endpoint)> {
    ensure!(!endpoints.is_empty(), "no saved endpoints");
    let mut pending = tokio::task::JoinSet::new();
    let config = Arc::new(sill_core::tls::client_config(id, pin, "sill/1")?);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut next = 0;
    let mut start = tokio::time::Instant::now();
    let mut last = None;
    loop {
        if next < endpoints.len() && tokio::time::Instant::now() >= start {
            let e = endpoints[next].clone();
            next += 1;
            let config = config.clone();
            pending.spawn(async move {
                crate::pair::dial_config(config, &e, "sill/1")
                    .await
                    .map(|l| (l, e))
            });
            start = tokio::time::Instant::now() + Duration::from_secs(1);
        }
        tokio::select! {
            result=pending.join_next(),if !pending.is_empty()=>{match result.unwrap()? {Ok(v)=>return Ok(v),Err(e)=>{last=Some(e);if next==endpoints.len() && pending.is_empty(){return Err(last.unwrap());}start=tokio::time::Instant::now();}}},
            _=tokio::time::sleep_until(start),if next<endpoints.len()=>{},
            _=tokio::time::sleep_until(deadline)=>return Err(last.unwrap_or_else(||anyhow::anyhow!("all endpoints timed out")))
        }
    }
}
/// UI commands use the existing ordered writer; hook callbacks only enqueue work.
pub enum Command {
    Input(sill_core::payloads::InputEvent),
    Viewport(Viewport),
    Source(StreamSource),
    KeyMode(crate::keymap::KeyMode),
    Redraw,
    RecreateDevice,
    Disconnect,
}
#[derive(Debug, Serialize)]
pub struct LiveStats {
    pub rtt_ms: i32,
    pub decode_ms_p50: f64,
    pub decode_ms_p95: f64,
    pub decoder: String,
    pub host_os: crate::keymap::HostOs,
    pub key_map: crate::keymap::KeyMode,
    /// Actual Hello payload, recorded to verify the host receives literal usages.
    pub hello: serde_json::Value,
    pub last_key_event: Option<serde_json::Value>,
    pub decoder_resets: u64,
    pub keyframe_requests: u64,
}
pub enum Event {
    Catalog(serde_json::Value),
    Host(SavedHost),
    Cursor(CursorShape),
    Stats(LiveStats),
}
pub trait Observer {
    fn event(&mut self, event: Event) -> Result<()>;
}
pub struct Interactive<'a> {
    pub commands: mpsc::UnboundedReceiver<Command>,
    pub observer: &'a mut dyn Observer,
}
pub async fn run<T>(
    link: TlsLink<T>,
    host: &mut SavedHost,
    store: Option<&HostStore>,
    options: Options,
    decoder: &mut impl Decoder,
    connect_tls_ms: f64,
) -> Result<Timings>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_inner(link, host, store, options, decoder, connect_tls_ms, None).await
}
/// Runs until disconnect, preserving the headless startup, liveness and recovery behavior.
pub async fn run_interactive<T>(
    link: TlsLink<T>,
    host: &mut SavedHost,
    store: Option<&HostStore>,
    options: Options,
    decoder: &mut impl Decoder,
    interactive: Interactive<'_>,
) -> Result<Timings>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_inner(link, host, store, options, decoder, 0., Some(interactive)).await
}
#[allow(clippy::too_many_arguments)]
async fn run_inner<T>(
    link: TlsLink<T>,
    host: &mut SavedHost,
    store: Option<&HostStore>,
    options: Options,
    decoder: &mut impl Decoder,
    connect_tls_ms: f64,
    mut interactive: Option<Interactive<'_>>,
) -> Result<Timings>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ensure!(
        link.alpn() == "sill/1" && link.peer_key() == host.pin()?,
        "session authentication mismatch"
    );
    ensure!(
        options.frames > 0 && matches!(options.fps, 60 | 120),
        "frames must be positive; fps must be 60 or 120"
    );
    let mut viewport = Viewport {
        width: options.width,
        height: options.height,
        scale: Some(options.scale),
        fps: Some(options.fps),
        local_cursor: Some(true),
    };
    ensure!(viewport.valid(), "invalid viewport");
    let (mut reader, mut writer) = link.into_split();
    let (tx, mut out) = mpsc::channel::<Outgoing>(128);
    let (incoming, mut rx) = mpsc::channel::<Result<Message>>(32);
    let gap = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicU64::new(0));
    let rtt = Arc::new(AtomicU64::new(0));
    let mut tasks = Tasks(vec![]);
    let errors = incoming.clone();
    tasks.0.push(tokio::spawn(async move {
        while let Some(m) = out.recv().await {
            let result = tokio::time::timeout(WRITE_TIMEOUT, m.message.write(&mut writer))
                .await
                .context("socket write stalled for 5 s")
                .and_then(|r| r);
            if let Err(e) = result {
                if let Some(written) = m.written {
                    let _ = written.send(Err(format!("{e:#}")));
                }
                let _ = errors.send(Err(anyhow::anyhow!("write failed: {e}"))).await;
                return Err(e);
            }
            if let Some(written) = m.written {
                let _ = written.send(Ok(()));
            }
        }
        writer.shutdown().await?;
        Ok(())
    }));
    let preflight = !options.initial_messages.is_empty();
    let initial_messages = options.initial_messages;
    let (g, n, r) = (gap.clone(), received.clone(), rtt.clone());
    tasks.0.push(tokio::spawn(async move {
        for message in initial_messages {
            if incoming.send(Ok(message)).await.is_err() {
                return Ok(());
            }
        }
        loop {
            match read_message(&mut reader, &r).await {
                Ok(m) => {
                    if m.kind == kind::FRAME {
                        n.fetch_add(1, Ordering::Relaxed);
                        match incoming.try_send(Ok(m)) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                g.store(true, Ordering::Relaxed);
                            }
                            Err(_) => break,
                        }
                    } else if incoming.send(Ok(m)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = incoming.send(Err(e)).await;
                    break;
                }
            }
        }
        Ok(())
    }));
    let hello_message = Message::json(kind::HELLO, &hello())?;
    let hello_payload: serde_json::Value = serde_json::from_slice(&hello_message.payload)?;
    if !preflight {
        send(&tx, hello_message).await?;
    }
    let began = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut second = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    let mut ready = false;
    let mut selection: Option<StartupSelection> = None;
    let mut streaming = false;
    let mut params: Option<Parameters> = None;
    let mut need_key = true;
    let mut recovery = Recovery::default();
    let mut times = Timings {
        connect_tls_ms,
        ..Default::default()
    };
    let mut decode_ms = vec![];
    let mut ages = vec![];
    let mut rtts = vec![];
    let mut second_frames = 0;
    let mut script = options.script.into_iter();
    let mut script_started = false;
    let mut script_at = Instant::now();
    let mut xy = [0.5, 0.5];
    let mut first_decoded = None;
    let mut last_decoded_at = Instant::now();
    let mut last_key_event = None;
    let mut decoder_resets = 0;
    let mut keyframe_requests = 0;
    loop {
        let elapsed = began.elapsed().as_secs_f64();
        if !ready && elapsed > 10. {
            bail!("no window list in 10 s");
        }
        if interactive.is_none() && times.frames_decoded >= options.frames && !script_started {
            if let Some(path) = &options.png {
                decoder.rgba()?.save(path)?;
            }
            script_started = true;
        }
        if script_started && Instant::now() >= script_at {
            if let Some(step) = script.next() {
                match &step {
                    Step::Wait { wait_ms } => {
                        script_at = Instant::now() + Duration::from_millis(*wait_ms);
                    }
                    Step::Png { png } => decoder.rgba()?.save(std::path::Path::new(png))?,
                    _ => {
                        for e in step.events(&mut xy, host.os, host.key_mode)? {
                            send(&tx, crate::input::message(&e)?).await?;
                        }
                    }
                }
                // Yield to the receiver between script steps, even without an explicit wait.
                tokio::task::yield_now().await;
            } else {
                break;
            }
        }
        tokio::select! {
            command=async { interactive.as_mut().expect("guarded interactive").commands.recv().await }, if interactive.is_some()=>{
                match command {
                    None | Some(Command::Disconnect)=>break,
                    Some(Command::RecreateDevice)=>if let Err(e)=decoder.recreate_device() {
                        if e.is::<crate::video::FatalPresentation>() {return Err(e);}
                        need_key=true;decoder.reset();decoder_resets+=1;recovery.interrupted(elapsed);
                    },
                    Some(Command::Redraw)=>if let Err(e)=decoder.redraw() {
                        if e.is::<crate::video::FatalPresentation>() {return Err(e);}
                        need_key=true;decoder.reset();decoder_resets+=1;recovery.interrupted(elapsed);
                    },
                    Some(Command::Input(e))=>{
                        if ready {
                            let msg=crate::input::message(&e)?;
                            if matches!(e,sill_core::payloads::InputEvent::Key{..}) {last_key_event=Some(serde_json::from_slice(&msg.payload)?);}
                            send(&tx,msg).await?;
                        }
                    },
                    Some(Command::Viewport(v))=>{ensure!(v.valid(),"invalid viewport");viewport=v;if ready {send(&tx,Message::json(kind::VIEWPORT,&viewport)?).await?;}},
                    Some(Command::Source(s))=>{
                        if ready {select_source(&tx,s).await?;}
                        // An established static stream may send no new frame for
                        // a repeated pick. Startup monitoring ends at its first video.
                        if times.hello_first_frame_ms.is_none(){selection=Some(StartupSelection::new(s));}
                    },
                    Some(Command::KeyMode(mode))=>{host.key_mode=mode;if let Some(s)=store {s.upsert(host.clone())?;}},
                }
            },
            m=rx.recv()=>{
                let m=m.context("session reader stopped")??;
                match m.kind {
                    kind::WINDOW_LIST=>{
                        let catalog:serde_json::Value=serde_json::from_slice(&m.payload)?;
                        if !ready {
                            let selected=selection.as_ref().map(|s|Ok(s.selected)).unwrap_or_else(||source(&catalog,&options.source))
                                .with_context(||format!("could not select requested source {:?}",options.source))?;
                            tracing::info!(requested = %options.source, ?selected, "selecting source from catalog");
                            send(&tx,Message::json(kind::FETCH_MENU,&serde_json::json!({"token":1}))?).await?;
                            send(&tx,Message::json(kind::VIEWPORT,&viewport)?).await?;
                            select_source(&tx,selected).await?;
                            selection=Some(StartupSelection::new(selected));
                            ready=true;streaming=true;host.last_connected=Some(wire::now());if let Some(s)=store{s.upsert(host.clone())?;}
                        }
                        if let Some(ui)=interactive.as_mut(){ui.observer.event(Event::Catalog(catalog))?;}
                    },
                    kind::PARAMETER_SETS=>if let Ok(p)=Parameters::parse(&m.payload) && params.as_ref()!=Some(&p) {decoder.configure(&p)?;params=Some(p);need_key=true;},
                    kind::FRAME=>{
                        if let Some(s)=selection.as_mut(){s.video_received=true;}
                        second_frames+=1;ages.push(((wire::now()-m.timestamp)*1000.).max(0.) as i32);
                        times.hello_first_frame_ms.get_or_insert(elapsed*1000.);
                        if m.keyframe {times.first_keyframe_ms.get_or_insert(elapsed*1000.);}
                        // Hosts emit nothing on static screens. Only actual queue loss
                        // or decode failure invalidates the reference chain over TCP.
                        if gap.swap(false,Ordering::Relaxed) {need_key=true;decoder.reset();decoder_resets+=1;recovery.interrupted(elapsed);}
                        if need_key && !m.keyframe {continue;}
                        let Some(p)=&params else {continue;};
                        let start=Instant::now();let result=p.frame(&m.payload).and_then(|mut bytes|{if need_key {let mut all=p.annex_b();all.append(&mut bytes);bytes=all;}decoder.decode(&bytes,m.timestamp)});
                        match result {Ok(n)=>{decode_ms.push(start.elapsed().as_secs_f64()*1000.);times.frames_decoded+=n as u64;if n>0{first_decoded.get_or_insert_with(Instant::now);last_decoded_at=Instant::now();if m.keyframe{need_key=false;recovery.picture_back(elapsed);}}},Err(e)=>{if e.is::<crate::video::FatalPresentation>() {return Err(e);}need_key=true;decoder.reset();decoder_resets+=1;recovery.interrupted(elapsed);}}
                    },
                    kind::HOST_SETTINGS=>{if let Ok(v)=serde_json::from_slice::<serde_json::Value>(&m.payload){host.os=crate::keymap::HostOs::from_wire(v["os"].as_str());host.platform=v["os"].as_str().map(str::to_owned);if let Some(ui)=interactive.as_mut(){ui.observer.event(Event::Host(host.clone()))?;}
                        if let Some(s)=store{s.upsert(host.clone())?;}}},
                    kind::MAC_INFO=>{if host.apply_info(&m.payload).unwrap_or(false) {if let Some(ui)=interactive.as_mut(){ui.observer.event(Event::Host(host.clone()))?;}
                        if let Some(s)=store {s.upsert(host.clone())?;}}},
                    kind::CURSOR_SHAPE=>{if let Ok(shape)=CursorShape::decode(&m.payload) && let Some(ui)=interactive.as_mut(){ui.observer.event(Event::Cursor(shape))?;}},
                    kind::PING=>send(&tx,Message::new(kind::PONG,m.payload)).await?,
                    kind::PONG=>if m.payload.len()==8 {let sent=f64::from_be_bytes(m.payload[..].try_into()?);let now=began.elapsed().as_secs_f64();if sent.is_finite() && sent<=now{rtts.push(((now-sent)*1000.).round() as i32);}},
                    kind::GOODBYE=>{let g:serde_json::Value=serde_json::from_slice(&m.payload).unwrap_or_default();return Err(goodbye(g["reason"].as_str().unwrap_or(""),g["message"].as_str().unwrap_or("")));},
                    _=>{}
                }
            },
            _=tick.tick()=>{
                if ready && let Some(s)=selection.as_ref() {
                    s.check_deadline(s.began.elapsed())?;
                }
                send(&tx,Message::new(kind::PING,began.elapsed().as_secs_f64().to_be_bytes().to_vec())).await?;
                if recovery.ask(elapsed,streaming,rtt.load(Ordering::Relaxed) as f64){send(&tx,Message::new(kind::KEYFRAME_REQUEST,vec![])).await?;keyframe_requests+=1;}
            },
            _=second.tick()=>{
                let (age,max_age)=sample(&mut ages);let (round,max_round)=sample(&mut rtts);if max_round>=0{rtt.store(max_round as u64,Ordering::Relaxed);}
                let stats=serde_json::json!({"fps":second_frames,"frameAgeMs":age,"frameAgeMaxMs":max_age,"rttMs":round,"rttMaxMs":max_round,"device":crate::identity::computer_name()});second_frames=0;
                send(&tx,Message::json(kind::CLIENT_STATS,&stats)?).await?;
                if let Some(ui)=interactive.as_mut(){
                    ui.observer.event(Event::Stats(LiveStats {
                        rtt_ms:round,
                        decode_ms_p50:percentile(&mut decode_ms,0.5),decode_ms_p95:percentile(&mut decode_ms,0.95),
                        decoder:decoder.name().into(),host_os:host.os,key_map:host.key_mode,hello:hello_payload.clone(),last_key_event:last_key_event.clone(),decoder_resets,keyframe_requests,
                    }))?;
                    decode_ms.clear();
                }
            },
            _=tokio::time::sleep_until(script_at.into()),if script_started && script_at>Instant::now()=>{},
        }
        // A live host with ticks but no decodable video must not hang an ssh job forever.
        ensure!(
            (interactive.is_some() && first_decoded.is_some())
                || script_started
                || last_decoded_at.elapsed() < Duration::from_secs(30),
            "no decoded frame for 30 s"
        );
    }
    // A FIFO barrier ensures all scripted input has actually reached the socket before teardown.
    drop(tx);
    tokio::time::timeout(Duration::from_secs(5), &mut tasks.0[0]).await???;
    times.frames_received = received.load(Ordering::Relaxed);
    times.frames_dropped = times.frames_received.saturating_sub(times.frames_decoded);
    times.decode_ms_p50 = percentile(&mut decode_ms, 0.5);
    times.decode_ms_p95 = percentile(&mut decode_ms, 0.95);
    times.decode_ms_max = decode_ms.last().copied().unwrap_or(0.);
    times.achieved_fps = first_decoded
        .map(|start: Instant| {
            times.frames_decoded.saturating_sub(1) as f64 / start.elapsed().as_secs_f64().max(0.001)
        })
        .unwrap_or(0.);
    times.decoder = decoder.name().into();
    times.adapter = decoder.adapter().into();
    Ok(times)
}

fn hello() -> Hello {
    Hello {
        protocol: Some(1),
        app_version: Some(env!("CARGO_PKG_VERSION").into()),
        build: Some("1".into()),
        device: Some(crate::identity::computer_name()),
        platform: Some("windows".into()),
        keys: Some("exact".into()),
        text_focus: Some(1),
        ..Default::default()
    }
}
/// A connected socket plus its first protocol messages, owned by one persistent
/// runtime through the sheet-to-stream handoff. No second dial or Hello is sent.
pub struct Prepared {
    pub link: TlsLink<tokio::net::TcpStream>,
    pub messages: Vec<Message>,
}
pub async fn prepare(mut link: TlsLink<tokio::net::TcpStream>) -> Result<Prepared> {
    tokio::time::timeout(Duration::from_secs(20), async {
        link.send(
            kind::HELLO,
            &serde_json::to_vec(&hello())?,
            sill_core::link::Lane::Control,
        )
        .await?;
        let mut messages = Vec::new();
        let mut bytes = 0usize;
        loop {
            let message = link.receive().await?;
            if message.kind == kind::PING {
                link.send(kind::PONG, &message.payload, sill_core::link::Lane::Control)
                    .await?;
                continue;
            }
            bytes += message.payload.len();
            ensure!(bytes <= 4 << 20, "host startup messages exceed 4 MiB");
            if message.kind == kind::GOODBYE {
                let g: serde_json::Value =
                    serde_json::from_slice(&message.payload).unwrap_or_default();
                let reason = g["reason"].as_str().unwrap_or("");
                return Err(goodbye(reason, g["message"].as_str().unwrap_or("")));
            }
            let ready = message.kind == kind::WINDOW_LIST;
            messages.push(message);
            ensure!(messages.len() <= 16, "host sent too many startup messages");
            if ready {
                return Ok(Prepared { link, messages });
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("The connection timed out. Check the address and try again."))?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_deadline_allows_15_seconds_and_stops_on_video_or_deselection() {
        let selected = StreamSource::Window { id: 42 };
        let mut startup = StartupSelection::new(selected);
        for millis in [0, 2_000, 4_000, 10_000, 14_999] {
            startup
                .check_deadline(Duration::from_millis(millis))
                .unwrap();
            assert_eq!(startup.selected, selected);
        }
        assert_eq!(
            startup
                .check_deadline(Duration::from_secs(15))
                .unwrap_err()
                .to_string(),
            "source selection Window { id: 42 } produced no video within 15 s"
        );
        startup.video_received = true;
        startup.check_deadline(Duration::from_secs(30)).unwrap();
        StartupSelection::new(StreamSource::None {})
            .check_deadline(Duration::from_secs(30))
            .unwrap();
    }
    #[tokio::test]
    async fn selection_waits_for_socket_write_and_reports_writer_failure() {
        let (tx, mut rx) = mpsc::channel::<Outgoing>(1);
        let selected = StreamSource::Window { id: 42 };
        let mut selecting = Box::pin(select_source(&tx, selected));
        let outgoing = tokio::select! {
            m = rx.recv() => m.unwrap(),
            _ = &mut selecting => panic!("selection finished before write"),
        };
        assert_eq!(outgoing.message.kind, kind::SELECT_SOURCE);
        assert_eq!(
            serde_json::from_slice::<StreamSource>(&outgoing.message.payload).unwrap(),
            selected
        );
        // Writer termination must fail immediately, instead of setting ready.
        drop(outgoing);
        assert!(
            selecting
                .await
                .unwrap_err()
                .to_string()
                .contains("before writing source selection")
        );

        let writer = tokio::spawn(async move {
            rx.recv()
                .await
                .unwrap()
                .written
                .unwrap()
                .send(Err("socket write stalled for 5 s".into()))
                .unwrap();
            rx.recv()
                .await
                .unwrap()
                .written
                .unwrap()
                .send(Ok(()))
                .unwrap();
        });
        assert!(
            select_source(&tx, selected)
                .await
                .unwrap_err()
                .to_string()
                .contains("source selection write failed: socket write stalled for 5 s")
        );
        select_source(&tx, selected).await.unwrap();
        writer.await.unwrap();
    }
    #[tokio::test]
    async fn fragmented_headers_caps_and_unknown_kinds() {
        let (mut w, mut r) = tokio::io::duplex(32);
        let writer = tokio::spawn(async move {
            let m = Message::new(222, vec![1, 2, 3]);
            for b in m.header().unwrap().into_iter().chain(m.payload) {
                w.write_all(&[b]).await.unwrap();
                tokio::task::yield_now().await;
            }
            let mut h = [0; 14];
            h[0] = kind::TICK;
            h[10..14].copy_from_slice(&(4u32 * 1024 * 1024 + 1).to_be_bytes());
            w.write_all(&h).await.unwrap();
        });
        let rtt = AtomicU64::new(0);
        let m = read_message(&mut r, &rtt).await.unwrap();
        assert_eq!(m.kind, 222);
        assert_eq!(m.payload, [1, 2, 3]);
        assert!(read_message(&mut r, &rtt).await.is_err());
        writer.await.unwrap();
    }
    #[test]
    fn window_selection_and_stats_samples() {
        let v = serde_json::json!({"windows":[{"title":"HELLO world","id":4294967295u32}]});
        assert_eq!(
            source(&v, "window:hello").unwrap(),
            StreamSource::Window { id: u32::MAX }
        );
        assert!(source(&v, "window:missing").is_err());
        assert!(source(&v, "HELLO world").is_err());
        assert_eq!(sample(&mut vec![]), (-1, -1));
        assert_eq!(sample(&mut vec![10, 1, 3, 8]), (8, 10));
    }
}

#[cfg(test)]
mod end_tests {
    #[test]
    fn only_protocol_pairing_reasons_request_pairing() {
        for r in ["removed", "pairing", "unpaired"] {
            assert!(super::goodbye(r, "").is::<super::PairingNeeded>());
        }
        assert!(!super::goodbye("error", "DXGI_ERROR_DEVICE_REMOVED").is::<super::PairingNeeded>());
    }
}
