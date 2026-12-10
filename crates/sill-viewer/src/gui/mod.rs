//! Native Win32 shell. TLS/decode/presentation run together off the UI thread.
mod cursor;
pub mod drive;
mod hook;
mod render;

use crate::{
    decode::{Device, HevcDecoder, Mode},
    discovery::{self, Found, Row},
    hosts::{Endpoint, HostStore, SavedHost},
    identity, input,
    interaction::{FrameRect, Keyboard},
    keymap::KeyMode,
    session::{self, Command, Event, Observer},
    video::{Decoder, Parameters, Rgba},
};
use anyhow::{Context, Result, ensure};
use sill_core::payloads::{CursorShape, InputEvent, PointerAction, StreamSource};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{EM_SETCUEBANNER, EM_SETLIMITTEXT},
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const EVENT_MESSAGE: u32 = WM_APP + 1;
pub(super) const KEY_MESSAGE: u32 = WM_APP + 2;
// Read-only driver handshake: bit 0 = frame ready, bit 1 = captured, bit 2 = exact keys.
pub(super) const INPUT_STATE_MESSAGE: u32 = WM_APP + 3;
const CONNECT: usize = 100;
const REMOVE: usize = 101;
const HOST_KEYS: usize = 102;
const LIST: usize = 103;
const MANUAL: usize = 104;
const DISCONNECT: usize = 200;
const CAD: usize = 201;
const SEND_KEYS: usize = 202;
const MAC: usize = 210;
const EXACT: usize = 211;
const FIT: usize = 220;
const ONE: usize = 221;
const STATS: usize = 222;
pub(super) const RECREATE_DEVICE: usize = 223;
const SOURCE: usize = 1000;
const DIALOG_OK: usize = 300;
const DIALOG_CANCEL: usize = 301;

unsafe fn smsg(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { SendMessageW(hwnd, msg, Some(w), Some(l)) }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn text(hwnd: HWND) -> String {
    unsafe {
        let mut b = vec![0; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let n = GetWindowTextW(hwnd, &mut b);
        String::from_utf16_lossy(&b[..n as usize])
    }
}
fn set_text(hwnd: HWND, s: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide(s).as_ptr()));
    }
}
fn error(hwnd: HWND, s: &str) {
    tracing::error!("{s}");
    unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(wide(s).as_ptr()),
            w!("Sill Viewer"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[derive(Default)]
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
            dev_self: discovery::dev_self(flags.remove("--dev-self").is_some()),
        };
        ensure!(
            flags.is_empty(),
            "unknown GUI options {:?}",
            flags.keys().collect::<Vec<_>>()
        );
        Ok(options)
    }
}
#[derive(Clone, Copy)]
struct Settings {
    size: [u32; 2],
    fit: bool,
    repaint: bool,
    dpi: f64,
}
enum UiEvent {
    Found(Vec<Found>),
    Paired(u64, std::result::Result<SavedHost, String>),
    Refreshed(
        u64,
        std::result::Result<(Vec<SavedHost>, Vec<std::net::IpAddr>), String>,
    ),
    Stored(std::result::Result<(), String>),
    Resolved(u64, Endpoint, std::result::Result<SavedHost, String>),
    Session(u64, Event),
    Ended(u64, String),
    Frame(u64, [u32; 2]),
    Stats(u64, serde_json::Value),
}
#[derive(Clone)]
struct Notify {
    tx: mpsc::Sender<UiEvent>,
    hwnd: usize,
}
impl Notify {
    fn send(&self, event: UiEvent) {
        if self.tx.send(event).is_ok() {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    EVENT_MESSAGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}
struct Counts {
    presented: u64,
    since: Instant,
    frame: [u32; 2],
    decode_ms: Vec<f64>,
}
struct PresentDecoder {
    decoder: HevcDecoder,
    renderer: Option<render::Renderer>,
    hwnd: usize,
    parameters: Option<Parameters>,
    settings: Arc<Mutex<Settings>>,
    counts: Rc<RefCell<Counts>>,
    notify: Notify,
    generation: u64,
}
impl Decoder for PresentDecoder {
    fn configure(&mut self, p: &Parameters) -> Result<()> {
        self.decoder.configure(p)?;
        self.parameters = Some(p.clone());
        Ok(())
    }
    fn decode(&mut self, b: &[u8], ts: f64) -> Result<usize> {
        let start = Instant::now();
        let result = self.decoder.decode(b, ts);
        self.counts
            .borrow_mut()
            .decode_ms
            .push(start.elapsed().as_secs_f64() * 1000.);
        let n = match result {
            Ok(n) => n,
            Err(e) if self.decoder.device_lost() => return self.recover_device(e).map(|_| 0),
            Err(e) => return Err(e),
        };
        if n > 0
            && let Some(frame) = self.decoder.latest_frame()
        {
            let settings = *self
                .settings
                .lock()
                .map_err(|_| crate::video::FatalPresentation("render settings poisoned".into()))?;
            if let Ok(mut current) = self.settings.lock() {
                current.repaint = true;
            }
            if let Err(e) = self.present(&frame, settings) {
                drop(frame);
                return self.presentation_error(e).map(|_| 0);
            }
        }
        Ok(n)
    }
    fn redraw(&mut self) -> Result<()> {
        let settings = *self
            .settings
            .lock()
            .map_err(|_| crate::video::FatalPresentation("render settings poisoned".into()))?;
        if settings.repaint
            && let Some(frame) = self.decoder.latest_frame()
            && let Err(e) = self.present(&frame, settings)
        {
            drop(frame);
            self.presentation_error(e)?;
        }
        Ok(())
    }
    fn reset(&mut self) {
        self.decoder.reset()
    }
    fn recreate_device(&mut self) -> Result<()> {
        self.recover_device(anyhow::anyhow!("explicit local device recreation check"))
    }
    fn rgba(&mut self) -> Result<Rgba> {
        self.decoder.rgba()
    }
    fn name(&self) -> &str {
        self.decoder.name()
    }
    fn adapter(&self) -> &str {
        self.decoder.adapter()
    }
}
impl PresentDecoder {
    fn presentation_error(&mut self, e: anyhow::Error) -> Result<()> {
        use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
        let lost = self.decoder.device_lost()
            || e.downcast_ref::<windows::core::Error>().is_some_and(|e| {
                matches!(
                    e.code(),
                    DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
                )
            });
        if lost {
            self.recover_device(e)
        } else {
            Err(crate::video::FatalPresentation(format!("presentation failed: {e:#}")).into())
        }
    }
    fn recover_device(&mut self, cause: anyhow::Error) -> Result<()> {
        // Drop the old swapchain before creating another for this HWND.
        if let Some(renderer) = self.renderer.take() {
            renderer.retire();
        }
        let result = (|| -> Result<()> {
            let device = Device::new()?;
            self.decoder = HevcDecoder::with_device(Mode::Auto, Some(device.clone()))?;
            self.renderer = Some(render::Renderer::new(HWND(self.hwnd as *mut _), device)?);
            if let Some(p) = &self.parameters {
                self.decoder.configure(p)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            return Err(crate::video::FatalPresentation(format!(
                "device recreation failed: {e:#}; original: {cause:#}"
            ))
            .into());
        }
        tracing::warn!("D3D11 device recreated: {cause:#}");
        // Core recovery requests a keyframe and discards dependent frames.
        anyhow::bail!("device recreated; keyframe required")
    }
    fn present(&mut self, frame: &crate::decode::DecodedFrame, settings: Settings) -> Result<()> {
        if self
            .renderer
            .as_mut()
            .context("missing renderer")?
            .present(frame, settings.size, settings.fit)?
            .is_some()
        {
            if let Ok(mut current) = self.settings.lock()
                && current.size == settings.size
                && current.fit == settings.fit
            {
                current.repaint = false;
            }
            let mut c = self.counts.borrow_mut();
            c.presented += 1;
            let (w, h) = frame.size();
            if c.frame != [w, h] {
                c.frame = [w, h];
                self.notify.send(UiEvent::Frame(self.generation, c.frame));
            }
        }
        Ok(())
    }
}
struct Bridge {
    notify: Notify,
    generation: u64,
    counts: Rc<RefCell<Counts>>,
    capture: Arc<AtomicBool>,
    stats: Option<File>,
}
impl Observer for Bridge {
    fn event(&mut self, event: Event) -> Result<()> {
        if let Event::Stats(stats) = event {
            let mut c = self.counts.borrow_mut();
            c.decode_ms.sort_by(f64::total_cmp);
            let percentile = |q: f64| {
                c.decode_ms
                    .get(((c.decode_ms.len().saturating_sub(1)) as f64 * q).ceil() as usize)
                    .copied()
                    .unwrap_or(0.)
            };
            let mut v = serde_json::to_value(stats)?;
            v["decode_ms_p50"] = serde_json::json!(percentile(0.5));
            v["decode_ms_p95"] = serde_json::json!(percentile(0.95));
            c.decode_ms.clear();
            v["fps_presented"] =
                serde_json::json!(c.presented as f64 / c.since.elapsed().as_secs_f64().max(0.001));
            v["capture"] = serde_json::json!(self.capture.load(Ordering::Acquire));
            c.presented = 0;
            c.since = Instant::now();
            if let Some(f) = self.stats.as_mut() {
                serde_json::to_writer(&mut *f, &v)?;
                f.write_all(b"\n")?;
                f.flush()?;
            }
            self.notify.send(UiEvent::Stats(self.generation, v));
        } else {
            self.notify.send(UiEvent::Session(self.generation, event));
        }
        Ok(())
    }
}
struct Dialog {
    hwnd: HWND,
    edit: HWND,
    status: HWND,
    pair: Option<Endpoint>,
    busy: bool,
    id: u64,
}
struct App {
    hwnd: HWND,
    directory: PathBuf,
    options: Options,
    notify: Notify,
    rx: mpsc::Receiver<UiEvent>,
    stop: Arc<AtomicBool>,
    list: HWND,
    manual: HWND,
    status: HWND,
    children: Vec<HWND>,
    rows: Vec<Row>,
    found: Vec<Found>,
    saved: Vec<SavedHost>,
    store_busy: bool,
    store_writing: bool,
    lookup_id: u64,
    lookup_pending: bool,
    dialog: Option<Dialog>,
    dialog_id: u64,
    refresh_id: u64,
    menu_open: bool,
    menu_exiting: bool,
    pending_catalog: Option<serde_json::Value>,
    worker: Option<std::thread::JoinHandle<()>>,
    input_epoch: Arc<AtomicU32>,
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    generation: u64,
    settings: Arc<Mutex<Settings>>,
    capture: Arc<AtomicBool>,
    capture_on_frame: bool,
    hook: Option<hook::Hook>,
    keyboard: Keyboard,
    host: Option<SavedHost>,
    sources: Vec<(u32, String)>,
    source: String,
    source_menu: HMENU,
    keys_menu: HMENU,
    view_menu: HMENU,
    frame: [u32; 2],
    cursor_shape: Option<CursorShape>,
    cursor_rgba: Option<image::RgbaImage>,
    cursor: Option<cursor::Cursor>,
    cursor_scale: [f64; 2],
    xy: [f64; 2],
    buttons: u8,
    resize_at: Option<Instant>,
    show_stats: bool,
    stats: serde_json::Value,
    ime: bool,
    ime_high: Option<u16>,
    unicode_packet: bool,
    closing: bool,
    cancel_connect: Arc<AtomicBool>,
}
impl App {
    fn store(&self) -> HostStore {
        HostStore::new(&self.directory)
    }
    fn send(&self, c: Command) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(c);
        }
    }
    fn events(&self, events: Vec<InputEvent>) {
        for e in events {
            self.send(Command::Input(e));
        }
    }
    fn selected(&self) -> Option<&Row> {
        let i = unsafe { smsg(self.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
        self.rows.get(i as usize)
    }
    fn child(
        &mut self,
        class: PCWSTR,
        label: &str,
        style: WINDOW_STYLE,
        id: usize,
    ) -> Result<HWND> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(wide(label).as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                1,
                1,
                Some(self.hwnd),
                Some(HMENU(id as *mut _)),
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        unsafe {
            let font = GetStockObject(DEFAULT_GUI_FONT);
            smsg(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        }
        self.children.push(hwnd);
        Ok(hwnd)
    }
    fn init(&mut self) -> Result<()> {
        self.list = self.child(
            w!("LISTBOX"),
            "",
            WINDOW_STYLE(LBS_NOTIFY as u32) | WS_VSCROLL | WS_BORDER | WS_TABSTOP,
            LIST,
        )?;
        self.manual = self.child(
            w!("EDIT"),
            "",
            WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_BORDER | WS_TABSTOP,
            MANUAL,
        )?;
        self.child(w!("BUTTON"), "Connect / Pair", WS_TABSTOP, CONNECT)?;
        self.child(w!("BUTTON"), "Remove saved host", WS_TABSTOP, REMOVE)?;
        self.child(
            w!("BUTTON"),
            "Keys: Mac shortcuts / Exact keys",
            WS_TABSTOP,
            HOST_KEYS,
        )?;
        self.status = self.child(
            w!("STATIC"),
            "Discovering hosts… Select a host or enter an address below.",
            WINDOW_STYLE(0),
            0,
        )?;
        unsafe {
            smsg(
                self.manual,
                EM_SETCUEBANNER,
                WPARAM(0),
                LPARAM(w!("Manual address — host:7455").0 as isize),
            );
            SetTimer(Some(self.hwnd), 1, 25, None);
        }
        self.hook = Some(hook::Hook::install(
            self.hwnd,
            self.capture.clone(),
            self.input_epoch.clone(),
        )?);
        self.layout()?;
        self.store_busy(true);
        self.refresh()?;
        let notify = self.notify.clone();
        let stop = self.stop.clone();
        std::thread::spawn(move || {
            let mut previous = String::new();
            if let Err(e) = discovery::watch(&mut |found| {
                if stop.load(Ordering::Acquire) {
                    return false;
                }
                let current = format!("{found:?}");
                if current != previous {
                    previous = current;
                    notify.send(UiEvent::Found(found));
                }
                true
            }) {
                tracing::warn!("discovery: {e:#}");
            }
        });
        Ok(())
    }
    fn layout(&mut self) -> Result<()> {
        let mut r = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut r)?;
        }
        if let Ok(mut settings) = self.settings.lock() {
            settings.size = [r.right.max(0) as u32, r.bottom.max(0) as u32];
            settings.repaint = true;
            settings.dpi = unsafe { GetDpiForWindow(self.hwnd) } as f64 / 96.;
        }
        if self.commands.is_none() && self.children.len() >= 6 {
            let scale = unsafe { GetDpiForWindow(self.hwnd) } as f64 / 96.;
            let d = |n: f64| (n * scale).round() as i32;
            let width = r.right;
            let height = r.bottom;
            unsafe {
                MoveWindow(
                    self.list,
                    d(12.),
                    d(12.),
                    (width - d(24.)).max(1),
                    (height - d(164.)).max(1),
                    true,
                )?;
                MoveWindow(
                    self.manual,
                    d(12.),
                    height - d(140.),
                    (width - d(24.)).max(1),
                    d(27.),
                    true,
                )?;
                MoveWindow(
                    self.children[2],
                    d(12.),
                    height - d(103.),
                    d(135.),
                    d(30.),
                    true,
                )?;
                MoveWindow(
                    self.children[3],
                    d(155.),
                    height - d(103.),
                    d(160.),
                    d(30.),
                    true,
                )?;
                MoveWindow(
                    self.children[4],
                    d(12.),
                    height - d(66.),
                    d(290.),
                    d(27.),
                    true,
                )?;
                MoveWindow(
                    self.status,
                    d(12.),
                    height - d(32.),
                    (width - d(24.)).max(1),
                    d(26.),
                    true,
                )?;
            }
        }
        self.resize_at = Some(Instant::now());
        Ok(())
    }
    fn refresh(&mut self) -> Result<()> {
        self.refresh_id += 1;
        let id = self.refresh_id;
        let store = self.store();
        let notify = self.notify.clone();
        std::thread::spawn(move || {
            let result = store
                .load()
                .map(|saved| (saved, discovery::local_addresses()));
            notify.send(UiEvent::Refreshed(id, result.map_err(|e| format!("{e:#}"))));
        });
        Ok(())
    }
    fn refreshed(&mut self, saved: Vec<SavedHost>, local: Vec<std::net::IpAddr>) -> Result<()> {
        let selected = self.selected().map(|r| (r.id.clone(), r.name.clone()));
        self.rows = discovery::merge(&saved, &self.found, None, &local, self.options.dev_self);
        unsafe {
            smsg(self.list, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            smsg(self.list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        }
        for (i, r) in self.rows.iter().enumerate() {
            let mode = saved
                .iter()
                .find(|h| Some(&h.id) == r.id.as_ref())
                .map(|h| h.key_mode)
                .unwrap_or_default();
            let label = format!(
                "{}  |  {:?}  |  {}  |  {}  |  Keys: {}",
                r.name,
                r.os,
                r.addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                if r.id.is_some() { "paired" } else { "pair" },
                mode_name(mode)
            );
            unsafe {
                smsg(
                    self.list,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(wide(&label).as_ptr() as isize),
                );
                if selected
                    .as_ref()
                    .is_some_and(|s| s == &(r.id.clone(), r.name.clone()))
                {
                    smsg(self.list, LB_SETCURSEL, WPARAM(i), LPARAM(0));
                }
            }
        }
        unsafe {
            smsg(self.list, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(Some(self.list), None, true);
        }
        self.saved = saved;
        if let Some(host) = self.options.host.take() {
            self.connect_requested(&host)?;
        }
        Ok(())
    }
    fn connect_requested(&mut self, requested: &str) -> Result<()> {
        let resolved = crate::hosts::resolve_saved(&self.saved, requested, &self.found);
        match resolved {
            Ok(h) => self.start(h),
            Err(_) => {
                let endpoint = Endpoint::parse(requested)?;
                self.lookup_id += 1;
                let id = self.lookup_id;
                self.lookup_pending = true;
                self.store_busy(true);
                let saved = self.saved.clone();
                let requested = requested.to_owned();
                let notify = self.notify.clone();
                std::thread::spawn(move || {
                    let result = discovery::browse(Duration::from_secs(1))
                        .and_then(|found| crate::hosts::resolve_saved(&saved, &requested, &found));
                    notify.send(UiEvent::Resolved(
                        id,
                        endpoint,
                        result.map_err(|e| format!("{e:#}")),
                    ));
                });
                Ok(())
            }
        }
    }
    fn connect_selected(&mut self) -> Result<()> {
        let manual = text(self.manual);
        if !manual.trim().is_empty() {
            return self.connect_requested(&manual);
        }
        let row = self
            .selected()
            .context("Select a host or enter an address")?;
        if let Some(id) = &row.id {
            let mut h = self
                .saved
                .iter()
                .find(|h| &h.id == id)
                .cloned()
                .context("saved host disappeared")?;
            h.discovered = row.addresses.clone();
            self.start(h)
        } else {
            let endpoint = row
                .addresses
                .first()
                .context("host has no address")?
                .clone();
            self.open_dialog(Some(endpoint))
        }
    }
    fn start(&mut self, host: SavedHost) -> Result<()> {
        ensure!(
            self.commands.is_none() && self.dialog.is_none(),
            "already connecting or a dialog is open"
        );
        self.release();
        self.cancel_connect = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.commands = Some(tx);
        self.host = Some(host.clone());
        self.frame = [0, 0];
        self.stats = serde_json::Value::Null;
        self.cursor = None;
        self.cursor_shape = None;
        self.cursor_rgba = None;
        self.sources.clear();
        self.source = self
            .options
            .source
            .clone()
            .unwrap_or_else(|| "desktop".into());
        for c in &self.children {
            unsafe {
                let _ = ShowWindow(*c, SW_HIDE);
            }
        }
        self.menus()?;
        if self.options.fullscreen {
            self.fullscreen()?;
        }
        // SetMenu/SetWindowPos send nested WM_SIZE while App is borrowed.
        self.layout()?;
        self.title();
        let notify = self.notify.clone();
        let directory = self.directory.clone();
        let settings = self.settings.clone();
        let capture = self.capture.clone();
        let stats_path = self.options.stats_file.clone();
        let source = self.source.clone();
        let hwnd = self.hwnd.0 as usize;
        let cancel_connect = self.cancel_connect.clone();
        self.worker = Some(std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<()> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(async {
                        let store = HostStore::new(&directory);
                        let id = identity::load(&directory)?;
                        let mut host = host;
                        let mut endpoints=host.endpoints();
                        if let Ok(found)=tokio::task::spawn_blocking(||discovery::browse(Duration::from_secs(1))).await?
                            && let Some(row)=discovery::merge(&[host.clone()],&found,None,&[],true).into_iter().find(|r|r.id.as_deref()==Some(&host.id)) {endpoints=row.addresses;}

                        if cancel_connect.load(Ordering::Acquire){return Ok(());}
                        let connecting=session::connect(&id,&endpoints,host.pin()?);tokio::pin!(connecting);
                        let (link,endpoint)=loop{tokio::select!{
                            result=&mut connecting=>break result?,
                            _=tokio::time::sleep(Duration::from_millis(50))=>{if cancel_connect.load(Ordering::Acquire){return Ok(());}}
                        }};
                        host.last_worked = Some(endpoint);
                        let device = Device::new()?;
                        let renderer = render::Renderer::new(HWND(hwnd as *mut _), device.clone())?;
                        let counts = Rc::new(RefCell::new(Counts {
                            presented: 0,
                            since: Instant::now(),
                            frame: [0, 0],
                            decode_ms: vec![],
                        }));
                        let mut decoder = PresentDecoder {
                            decoder: HevcDecoder::with_device(Mode::Auto, Some(device))?,
                            renderer: Some(renderer),
                            hwnd,
                            parameters: None,
                            settings: settings.clone(),
                            counts: counts.clone(),
                            notify: notify.clone(),
                            generation,
                        };
                        let stats = stats_path
                            .map(|p| OpenOptions::new().create(true).append(true).open(p))
                            .transpose()?;
                        let mut bridge = Bridge {
                            notify: notify.clone(),
                            generation,
                            counts,
                            capture,
                            stats,
                        };
                        let initial = *settings.lock().map_err(|_| anyhow::anyhow!("settings poisoned"))?;
                        let viewport = crate::interaction::viewport(initial.size, initial.dpi);
                        let options = session::Options {
                            source,
                            width: viewport.width,
                            height: viewport.height,
                            scale: viewport.scale.unwrap_or(1.),
                            ..Default::default()
                        };
                        session::run_interactive(
                            link,
                            &mut host,
                            Some(&store),
                            options,
                            &mut decoder,
                            session::Interactive {
                                commands: rx,
                                observer: &mut bridge,
                            },
                        )
                        .await?;
                        Ok(())
                    })
                },
            ));
            let reason = match result {
                Ok(Ok(())) => "Disconnected".into(),
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "Session worker panicked; see viewer.log".into(),
            };
            tracing::info!("session ended: {reason}");
            notify.send(UiEvent::Ended(generation, reason));
        }));
        Ok(())
    }
    fn fullscreen(&self) -> Result<()> {
        unsafe {
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info).as_bool(),
                "monitor info"
            );
            SetWindowLongPtrW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
            SetWindowPos(
                self.hwnd,
                None,
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right - info.rcMonitor.left,
                info.rcMonitor.bottom - info.rcMonitor.top,
                SWP_FRAMECHANGED | SWP_NOZORDER,
            )?;
            Ok(())
        }
    }
    fn menus(&mut self) -> Result<()> {
        unsafe {
            let old = GetMenu(self.hwnd);
            let bar = CreateMenu()?;
            let connection = CreatePopupMenu()?;
            append(connection, DISCONNECT, "Disconnect")?;
            append(connection, CAD, "Ctrl+Alt+Del")?;
            append(connection, SEND_KEYS, "Send keys…")?;
            self.keys_menu = CreatePopupMenu()?;
            append(self.keys_menu, MAC, "Mac shortcuts")?;
            append(self.keys_menu, EXACT, "Exact keys")?;
            self.view_menu = CreatePopupMenu()?;
            append(self.view_menu, FIT, "Fit")?;
            append(self.view_menu, ONE, "1:1")?;
            append(self.view_menu, STATS, "Show stats")?;
            self.source_menu = CreatePopupMenu()?;
            append(self.source_menu, SOURCE, "Desktop")?;
            for (m, label) in [
                (connection, "Connection"),
                (self.keys_menu, "Keys"),
                (self.view_menu, "View"),
                (self.source_menu, "Source"),
            ] {
                AppendMenuW(bar, MF_POPUP, m.0 as usize, PCWSTR(wide(label).as_ptr()))?;
            }
            SetMenu(self.hwnd, Some(bar))?;
            if !old.is_invalid() {
                DestroyMenu(old)?;
            }
            self.menu_checks();
            Ok(())
        }
    }
    fn menu_checks(&self) {
        unsafe {
            if let Some(h) = &self.host {
                let _ = CheckMenuRadioItem(
                    self.keys_menu,
                    MAC as u32,
                    EXACT as u32,
                    if h.key_mode == KeyMode::Exact {
                        EXACT
                    } else {
                        MAC
                    } as u32,
                    MF_BYCOMMAND.0,
                );
            }
            let fit = self.settings.lock().map(|s| s.fit).unwrap_or(true);
            let _ = CheckMenuRadioItem(
                self.view_menu,
                FIT as u32,
                ONE as u32,
                if fit { FIT } else { ONE } as u32,
                MF_BYCOMMAND.0,
            );
            CheckMenuItem(
                self.view_menu,
                STATS as u32,
                (MF_BYCOMMAND
                    | if self.show_stats {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    })
                .0,
            );
            let _ = DrawMenuBar(self.hwnd);
        }
    }
    fn title(&self) {
        if let Some(h) = &self.host {
            let decoder = self.stats["decoder"].as_str().unwrap_or("connecting");
            let fps = self.stats["fps_presented"].as_f64().unwrap_or(0.);
            let state = if self.capture.load(Ordering::Acquire) {
                "Captured — Ctrl+Alt releases"
            } else {
                "Capture released — focus or click the stream to capture"
            };
            let extra = if self.show_stats {
                format!(
                    " — decode {:0.2}/{:0.2} ms p50/p95",
                    self.stats["decode_ms_p50"].as_f64().unwrap_or(0.),
                    self.stats["decode_ms_p95"].as_f64().unwrap_or(0.)
                )
            } else {
                String::new()
            };
            set_text(
                self.hwnd,
                &format!(
                    "Sill Viewer — {} — {} — {} ({}) — {:0.1} fps — Keys: {} ({:?}) — {}{}",
                    h.name,
                    self.source,
                    decoder,
                    if decoder == "d3d11va" { "hw" } else { "sw" },
                    fps,
                    mode_name(h.key_mode),
                    h.os,
                    state,
                    extra
                ),
            );
        } else {
            set_text(self.hwnd, "Sill Viewer — Hosts");
        }
    }
    fn release(&mut self) {
        self.capture_on_frame = false;
        self.capture.store(false, Ordering::Release);
        self.input_epoch.fetch_add(1, Ordering::AcqRel);
        self.ime = false;
        self.ime_high = None;
        self.unicode_packet = false;
        let events = self.keyboard.release();
        self.events(events);
        if self.buttons & 1 != 0 {
            self.send(Command::Input(input::pointer(
                PointerAction::LeftUp,
                self.xy,
            )));
        }
        if self.buttons & 2 != 0 {
            self.send(Command::Input(input::pointer(
                PointerAction::RightUp,
                self.xy,
            )));
        }
        self.buttons = 0;
        unsafe {
            let _ = ReleaseCapture();
        }
        self.title();
    }
    fn recapture(&mut self) -> Result<()> {
        if self.commands.is_some()
            && self.frame != [0, 0]
            && !self.capture.load(Ordering::Acquire)
            && !self.closing
            && self.dialog.is_none()
        {
            unsafe {
                let _ = SetFocus(Some(self.hwnd));
                ensure!(GetFocus() == self.hwnd, "could not focus stream for input");
            }
            ensure!(
                self.hook.as_ref().is_some_and(|h| h.active()),
                "keyboard hook unavailable"
            );
            self.input_epoch.fetch_add(1, Ordering::AcqRel);
            tracing::info!("input capture started");
            self.capture.store(true, Ordering::Release);
            self.title();
        }
        Ok(())
    }
    fn rect(&self) -> FrameRect {
        let s = self.settings.lock().map(|s| *s).unwrap_or(Settings {
            size: [0, 0],
            fit: true,
            repaint: true,
            dpi: 1.,
        });
        FrameRect::layout(s.size, self.frame, s.fit)
    }
    fn update_cursor(&mut self) {
        if let (Some(shape), Some(rgba)) = (&self.cursor_shape, &self.cursor_rgba) {
            if self.frame.contains(&0) {
                return;
            }
            // Cursor dimensions are host logical points, independent of encoded
            // pixel density. Match iOS/Android point-sized cursor overlays.
            let dpi = self.settings.lock().map(|s| s.dpi).unwrap_or(1.);
            let scale = [dpi, dpi];
            if scale != self.cursor_scale || self.cursor.is_none() {
                match cursor::Cursor::from_rgba(shape, rgba, scale) {
                    Ok(c) => {
                        let mut p = POINT::default();
                        unsafe {
                            if GetCursorPos(&mut p).is_ok() {
                                let _ = ScreenToClient(self.hwnd, &mut p);
                                if self.rect().fractions(p.x as f64, p.y as f64).is_some()
                                    && GetForegroundWindow() == self.hwnd
                                {
                                    SetCursor(Some(c.handle()));
                                }
                            }
                        }
                        // Select the replacement before dropping an active old cursor.
                        self.cursor = Some(c);
                        self.cursor_scale = scale;
                    }
                    Err(e) => tracing::warn!("cursor: {e:#}"),
                }
            }
        }
    }
    fn open_dialog(&mut self, pair: Option<Endpoint>) -> Result<()> {
        if let Some(d) = &self.dialog {
            unsafe {
                let _ = SetForegroundWindow(d.hwnd);
            }
            return Ok(());
        }
        self.release();
        self.dialog_id += 1;
        let title = if pair.is_some() {
            "Pair host — 12-digit code"
        } else {
            "Send keys — e.g. ctrl+shift+escape"
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                w!("SillViewerDialog"),
                PCWSTR(wide(title).as_ptr()),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                460,
                210,
                Some(self.hwnd),
                None,
                Some(GetModuleHandleW(None)?.into()),
                Some(self.hwnd.0.cast()),
            )?
        };
        let control = |class, label: &str, id, style, y, height| unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(wide(label).as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                12,
                y,
                420,
                height,
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(GetModuleHandleW(None)?.into()),
                None,
            )
        };
        let edit = control(
            w!("EDIT"),
            "",
            302,
            WS_BORDER
                | WS_TABSTOP
                | WINDOW_STYLE(ES_AUTOHSCROLL as u32)
                | if pair.is_some() {
                    WINDOW_STYLE(ES_NUMBER as u32)
                } else {
                    WINDOW_STYLE(0)
                },
            14,
            28,
        )?;
        let status = control(
            w!("STATIC"),
            if pair.is_some() {
                "Enter the code shown on the host."
            } else {
                "Physical Windows modifier names use the active key map."
            },
            0,
            WINDOW_STYLE(0),
            50,
            48,
        )?;
        let _ = control(
            w!("BUTTON"),
            "OK",
            DIALOG_OK,
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            105,
            28,
        )?;
        if pair.is_some() {
            unsafe {
                smsg(edit, EM_SETLIMITTEXT, WPARAM(12), LPARAM(0));
            }
        }
        self.dialog = Some(Dialog {
            hwnd,
            edit,
            status,
            pair,
            busy: false,
            id: self.dialog_id,
        });
        unsafe {
            let _ = EnableWindow(self.hwnd, false);
            let _ = SetFocus(Some(edit));
        }
        Ok(())
    }
    fn dialog_ok(&mut self) -> Result<()> {
        let Some(dialog) = &mut self.dialog else {
            return Ok(());
        };
        if dialog.busy {
            return Ok(());
        }
        let value = text(dialog.edit);
        if let Some(endpoint) = dialog.pair.clone() {
            if value.len() != 12 || !value.bytes().all(|b| b.is_ascii_digit()) {
                set_text(dialog.status, "Enter exactly 12 digits.");
                return Ok(());
            }
            dialog.busy = true;
            set_text(dialog.status, "Pairing…");
            let directory = self.directory.clone();
            let notify = self.notify.clone();
            let id = dialog.id;
            std::thread::spawn(move || {
                let result = (|| -> Result<SavedHost> {
                    let id = identity::load(&directory)?;
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(crate::pair::by_code(
                            &id,
                            &endpoint,
                            &value,
                            &HostStore::new(&directory),
                        ))
                })();
                notify.send(UiEvent::Paired(id, result.map_err(|e| format!("{e:#}"))));
            });
        } else {
            let h = self.host.as_ref().context("not connected")?;
            let events = input::chord(&value, h.os, h.key_mode)?;
            self.events(events);
            self.close_dialog();
        }
        Ok(())
    }
    fn close_dialog(&mut self) {
        if let Some(d) = self.dialog.take() {
            unsafe {
                let _ = EnableWindow(self.hwnd, true);
                let _ = DestroyWindow(d.hwnd);
            }
        }
    }
    fn store_busy(&mut self, busy: bool) {
        self.store_busy = busy;
        for i in [2, 3, 4] {
            if let Some(hwnd) = self.children.get(i) {
                unsafe {
                    let _ = EnableWindow(*hwnd, !busy);
                }
            }
        }
    }
    fn command(&mut self, id: usize, notification: usize) -> Result<()> {
        if self.store_busy && matches!(id, CONNECT | REMOVE | HOST_KEYS | LIST) {
            return Ok(());
        }
        match id {
            CONNECT => self.connect_selected()?,
            LIST if notification == LBN_DBLCLK as usize => self.connect_selected()?,
            REMOVE => {
                let id = self
                    .selected()
                    .and_then(|r| r.id.clone())
                    .context("Select a saved host")?;
                self.store_busy(true);
                self.store_writing = true;
                let store = self.store();
                let notify = self.notify.clone();
                std::thread::spawn(move || {
                    notify.send(UiEvent::Stored(
                        store.remove(&id).map_err(|e| format!("{e:#}")),
                    ))
                });
            }
            HOST_KEYS => {
                let id = self
                    .selected()
                    .and_then(|r| r.id.clone())
                    .context("Pair this host to save its key setting")?;
                let mut h = self
                    .saved
                    .iter()
                    .find(|h| h.id == id)
                    .cloned()
                    .context("saved host disappeared")?;
                h.key_mode = if h.key_mode == KeyMode::Exact {
                    KeyMode::MacShortcuts
                } else {
                    KeyMode::Exact
                };
                self.store_busy(true);
                self.store_writing = true;
                let store = self.store();
                let notify = self.notify.clone();
                std::thread::spawn(move || {
                    notify.send(UiEvent::Stored(
                        store.upsert(h).map_err(|e| format!("{e:#}")),
                    ))
                });
            }
            DISCONNECT => {
                self.cancel_connect.store(true, Ordering::Release);
                self.release();
                self.send(Command::Disconnect);
            }
            CAD => self.events(input::cad()),
            SEND_KEYS => self.open_dialog(None)?,
            MAC | EXACT => {
                self.release();
                if let Some(h) = self.host.as_mut() {
                    h.key_mode = if id == MAC {
                        KeyMode::MacShortcuts
                    } else {
                        KeyMode::Exact
                    };
                    let mode = h.key_mode;
                    self.send(Command::KeyMode(mode));
                }
                self.menu_checks();
                self.title();
                if unsafe { GetForegroundWindow() } == self.hwnd
                    && unsafe { GetFocus() } == self.hwnd
                {
                    self.recapture()?;
                }
            }
            FIT | ONE => {
                if let Ok(mut s) = self.settings.lock() {
                    s.fit = id == FIT;
                    s.repaint = true;
                }
                self.menu_checks();
                self.update_cursor();
                self.send(Command::Redraw);
            }
            RECREATE_DEVICE => self.send(Command::RecreateDevice),
            STATS => {
                self.show_stats = !self.show_stats;
                self.menu_checks();
                self.title();
            }
            DIALOG_OK => self.dialog_ok()?,
            DIALOG_CANCEL => self.close_dialog(),
            SOURCE => {
                self.source = "Desktop".into();
                self.send(Command::Source(StreamSource::Desktop {}));
                self.title();
            }
            id if id > SOURCE && id <= SOURCE + self.sources.len() => {
                let (id, title) = self.sources[id - SOURCE - 1].clone();
                self.source = title;
                self.send(Command::Source(StreamSource::Window { id }));
                self.title();
            }
            _ => {}
        }
        Ok(())
    }
    fn catalog(&mut self, catalog: serde_json::Value) -> Result<()> {
        self.sources = catalog["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| {
                Some((
                    u32::try_from(w["id"].as_u64()?).ok()?,
                    w["title"].as_str().unwrap_or("Untitled").to_owned(),
                ))
            })
            .take(4000)
            .collect();
        if let Some(wanted) = self.source.strip_prefix("window:")
            && let Some((_, title)) = self
                .sources
                .iter()
                .find(|(_, title)| title.to_lowercase().contains(&wanted.to_lowercase()))
        {
            self.source = title.clone();
            self.title();
        }
        unsafe {
            while GetMenuItemCount(Some(self.source_menu)) > 1 {
                DeleteMenu(self.source_menu, 1, MF_BYPOSITION)?;
            }
        }
        for (i, (_, title)) in self.sources.iter().enumerate() {
            append(self.source_menu, SOURCE + i + 1, &title.replace('&', "&&"))?;
        }
        Ok(())
    }
    fn drain(&mut self) -> Result<()> {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Found(found) => {
                    self.found = found;
                    if self.commands.is_none() {
                        self.refresh()?;
                    }
                }
                UiEvent::Refreshed(id, result)
                    if id == self.refresh_id && self.commands.is_none() && !self.closing =>
                {
                    match result {
                        Ok((saved, local)) => {
                            if !self.store_writing && !self.lookup_pending {
                                self.store_busy(false);
                            }
                            self.refreshed(saved, local)?;
                        }
                        Err(e) => {
                            if !self.store_writing && !self.lookup_pending {
                                self.store_busy(false);
                            }
                            set_text(self.status, &e);
                        }
                    }
                }
                UiEvent::Resolved(id, endpoint, result)
                    if id == self.lookup_id
                        && !self.closing
                        && self.commands.is_none()
                        && self.dialog.is_none() =>
                {
                    self.lookup_pending = false;
                    self.store_busy(false);
                    match result {
                        Ok(host) => self.start(host)?,
                        Err(_) => self.open_dialog(Some(endpoint))?,
                    }
                }
                UiEvent::Stored(result) => {
                    self.store_writing = false;
                    if let Err(e) = result {
                        set_text(self.status, &e);
                    }
                    self.refresh()?;
                }
                UiEvent::Paired(id, result)
                    if !self.closing && self.dialog.as_ref().is_some_and(|d| d.id == id) =>
                {
                    match result {
                        Ok(h) => {
                            let connect = self.dialog.is_some();
                            self.close_dialog();
                            self.refresh()?;
                            if connect {
                                self.start(h)?;
                            } else {
                                set_text(self.status, &format!("Paired {}", h.name));
                            }
                        }
                        Err(e) => {
                            if let Some(d) = &mut self.dialog {
                                d.busy = false;
                                set_text(d.status, &e);
                            } else {
                                error(self.hwnd, &e);
                            }
                        }
                    }
                }
                UiEvent::Frame(g, size) if g == self.generation => {
                    self.frame = size;
                    self.update_cursor();
                    // Initial focus can arrive before the first decoded frame.
                    if self.capture_on_frame {
                        self.capture_on_frame = false;
                        if unsafe { GetForegroundWindow() } == self.hwnd
                            && unsafe { GetFocus() } == self.hwnd
                        {
                            self.recapture()?;
                        }
                    }
                }
                UiEvent::Stats(g, stats) if g == self.generation => {
                    self.stats = stats;
                    self.title();
                }
                UiEvent::Session(g, event) if g == self.generation => match event {
                    Event::Host(mut h) => {
                        if self.host.as_ref().is_some_and(|old| old.os != h.os) {
                            self.release();
                        }
                        if let Some(old) = &self.host {
                            h.key_mode = old.key_mode;
                        }
                        self.host = Some(h);
                        self.title();
                    }
                    Event::Cursor(shape) => match cursor::Cursor::decode(&shape) {
                        Ok(rgba) => {
                            self.cursor_shape = Some(shape);
                            self.cursor_rgba = Some(rgba);
                            self.cursor_scale = [0., 0.];
                            self.update_cursor();
                        }
                        Err(e) => tracing::warn!("cursor PNG: {e:#}"),
                    },
                    Event::Catalog(catalog) => {
                        if self.menu_open || self.menu_exiting {
                            self.pending_catalog = Some(catalog);
                        } else {
                            self.catalog(catalog)?;
                        }
                    }
                    Event::Stats(_) => {}
                },
                UiEvent::Ended(g, reason) if g == self.generation => {
                    self.release();
                    self.commands = None;
                    self.host = None;
                    self.close_dialog();
                    self.cursor = None;
                    self.cursor_shape = None;
                    self.cursor_rgba = None;
                    self.pending_catalog = None;
                    self.menu_exiting = false;
                    unsafe {
                        let menu = GetMenu(self.hwnd);
                        SetMenu(self.hwnd, None)?;
                        if !menu.is_invalid() {
                            DestroyMenu(menu)?;
                        }
                        SetWindowLongPtrW(
                            self.hwnd,
                            GWL_STYLE,
                            (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
                        );
                        SetWindowPos(
                            self.hwnd,
                            None,
                            0,
                            0,
                            900,
                            600,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED,
                        )?;
                        for c in &self.children {
                            let _ = ShowWindow(*c, SW_SHOW);
                        }
                    }
                    set_text(self.status, &reason);
                    self.title();
                    self.layout()?;
                    self.refresh()?;
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn mouse(&mut self, msg: u32, w: WPARAM, l: LPARAM) -> Result<()> {
        if self.commands.is_none() {
            return Ok(());
        }
        let mut point = POINT {
            x: l.0 as i16 as i32,
            y: (l.0 >> 16) as i16 as i32,
        };
        if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
            unsafe {
                let _ = ScreenToClient(self.hwnd, &mut point);
            }
        }
        let rect = self.rect();
        let inside = rect.fractions(point.x as f64, point.y as f64);
        if msg == WM_LBUTTONDOWN && !self.capture.load(Ordering::Acquire) {
            tracing::info!(x=point.x,y=point.y,?rect,?inside,?self.frame,"capture click");
        }
        // Release drags even if the pointer is now outside the letterboxed picture.
        let up = matches!(msg, WM_LBUTTONUP | WM_RBUTTONUP);
        if inside.is_none() && !(up && self.buttons != 0) {
            return Ok(());
        }
        if matches!(
            msg,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        ) && !self.capture.load(Ordering::Acquire)
        {
            self.recapture()?;
            return Ok(());
        }
        if !self.capture.load(Ordering::Acquire) {
            return Ok(());
        }
        if (msg == WM_LBUTTONUP && self.buttons & 1 == 0)
            || (msg == WM_RBUTTONUP && self.buttons & 2 == 0)
        {
            return Ok(());
        }
        self.xy = inside.unwrap_or_else(|| rect.clamped(point.x as f64, point.y as f64));
        let action = match msg {
            WM_MOUSEMOVE => Some(PointerAction::Move),
            WM_LBUTTONDOWN => {
                self.buttons |= 1;
                Some(PointerAction::LeftDown)
            }
            WM_LBUTTONUP => {
                self.buttons &= !1;
                Some(PointerAction::LeftUp)
            }
            WM_RBUTTONDOWN => {
                self.buttons |= 2;
                Some(PointerAction::RightDown)
            }
            WM_RBUTTONUP => {
                self.buttons &= !2;
                Some(PointerAction::RightUp)
            }
            _ => None,
        };
        if let Some(action) = action {
            self.send(Command::Input(input::pointer(action, self.xy)));
        }
        if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
            unsafe {
                // An in-picture press belongs to this stream for the entire
                // drag. No DefWindowProc/menu activation may consume the click.
                let _ = SetFocus(Some(self.hwnd));
                SetCapture(self.hwnd);
            }
        }
        if up && self.buttons == 0 {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
            let [dx, dy] =
                crate::interaction::wheel((w.0 >> 16) as i16 as f64, msg == WM_MOUSEHWHEEL);
            self.send(Command::Input(input::scroll(self.xy, dx, dy)?));
        }
        // Middle/X buttons have no representation in the existing host protocol.
        Ok(())
    }
    fn dispatch(&mut self, msg: u32, w: WPARAM, l: LPARAM) -> Result<Option<LRESULT>> {
        match msg {
            INPUT_STATE_MESSAGE => {
                return Ok(Some(LRESULT(
                    (self.frame != [0, 0]) as isize
                        | ((self.capture.load(Ordering::Acquire) as isize) << 1)
                        | ((self
                            .host
                            .as_ref()
                            .is_some_and(|h| h.key_mode == KeyMode::Exact)
                            as isize)
                            << 2),
                )));
            }
            WM_KEYDOWN | WM_SYSKEYDOWN
                if !self.capture.load(Ordering::Acquire) && self.commands.is_some() =>
            {
                tracing::warn!(
                    vk = w.0,
                    "key ignored: capture released; click the stream to capture"
                );
                return Ok(None);
            }
            WM_COMMAND => self.command(w.0 & 0xffff, (w.0 >> 16) & 0xffff)?,
            EVENT_MESSAGE => self.drain()?,
            WM_TIMER => {
                if self.closing {
                    if self.worker.as_ref().is_none_or(|w| w.is_finished()) {
                        if let Some(worker) = self.worker.take() {
                            let _ = worker.join();
                        }
                        unsafe {
                            DestroyWindow(self.hwnd)?;
                        }
                    }
                    return Ok(Some(LRESULT(0)));
                }
                self.drain()?;
                if !self.menu_open {
                    self.menu_exiting = false;
                    if let Some(catalog) = self.pending_catalog.take() {
                        self.catalog(catalog)?;
                    }
                }
                if self.settings.lock().map(|s| s.repaint).unwrap_or(false) {
                    self.send(Command::Redraw);
                }
                if self.capture.load(Ordering::Acquire)
                    && (self.hook.as_ref().is_none_or(|h| !h.active())
                        || unsafe { GetForegroundWindow() } != self.hwnd
                        || unsafe { GetFocus() } != self.hwnd)
                {
                    self.release();
                }
                if self
                    .resize_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(150))
                {
                    self.resize_at = None;
                    self.update_cursor();
                    let s = *self
                        .settings
                        .lock()
                        .map_err(|_| anyhow::anyhow!("settings poisoned"))?;
                    if !s.size.contains(&0) {
                        let dpi = unsafe { GetDpiForWindow(self.hwnd) } as f64 / 96.;
                        self.send(Command::Viewport(crate::interaction::viewport(s.size, dpi)));
                    }
                }
            }
            WM_SIZE => self.layout()?,
            WM_DPICHANGED => {
                let r = unsafe { &*(l.0 as *const RECT) };
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
                self.layout()?;
            }
            WM_SETFOCUS => {
                self.capture_on_frame = self.commands.is_some() && self.frame == [0, 0];
                self.recapture()?;
            }
            WM_ENTERMENULOOP => {
                self.menu_open = true;
                self.release();
            }
            WM_EXITMENULOOP => {
                self.menu_open = false;
                self.menu_exiting = true;
            }
            WM_KILLFOCUS => self.release(),
            WM_ACTIVATE if w.0 & 0xffff == WA_INACTIVE as usize => self.release(),
            WM_CAPTURECHANGED if self.buttons != 0 && unsafe { GetCapture() } != self.hwnd => {
                self.release()
            }
            WM_MOUSEACTIVATE if self.commands.is_some() => {
                return Ok(Some(LRESULT(MA_ACTIVATE as isize)));
            }
            KEY_MESSAGE => {
                if self.capture.load(Ordering::Acquire)
                    && unsafe { GetForegroundWindow() } == self.hwnd
                    && !self.ime
                    && (l.0 as u64 >> 32) as u32 == self.input_epoch.load(Ordering::Acquire)
                {
                    let p = l.0 as usize;
                    let h = self.host.as_ref().context("missing host")?;
                    let (events, release) = self.keyboard.key(
                        w.0 as u16,
                        (p & 0xffff) as u16,
                        p & (1 << 16) != 0,
                        p & (1 << 17) != 0,
                        h.os,
                        h.key_mode,
                    );
                    self.events(events);
                    if release {
                        self.release();
                    }
                }
            }
            WM_SYSCOMMAND
                if self.capture.load(Ordering::Acquire) && w.0 & 0xfff0 == SC_KEYMENU as usize => {}
            WM_SYSKEYDOWN | WM_SYSKEYUP if self.capture.load(Ordering::Acquire) => {}
            WM_IME_STARTCOMPOSITION => {
                let events = self.keyboard.release();
                self.events(events);
                self.ime = true;
                return Ok(None);
            }
            WM_IME_ENDCOMPOSITION => {
                self.ime = false;
                self.ime_high = None;
                return Ok(None);
            }
            WM_IME_CHAR => {
                if self.capture.load(Ordering::Acquire) {
                    let u = w.0 as u16;
                    if (0xd800..=0xdbff).contains(&u) {
                        self.ime_high = Some(u);
                    } else {
                        let units = if let Some(high) = self.ime_high.take() {
                            vec![high, u]
                        } else {
                            vec![u]
                        };
                        self.send(Command::Input(InputEvent::Text {
                            text: String::from_utf16(&units)?,
                        }));
                    }
                }
            }
            WM_KEYDOWN if w.0 == VK_PACKET.0 as usize => {
                self.unicode_packet = true;
                return Ok(None);
            }
            WM_CHAR if self.unicode_packet => {
                self.unicode_packet = false;
                if self.capture.load(Ordering::Acquire) {
                    let u = w.0 as u16;
                    if (0xd800..=0xdbff).contains(&u) {
                        self.ime_high = Some(u);
                    } else {
                        let units = if let Some(high) = self.ime_high.take() {
                            vec![high, u]
                        } else {
                            vec![u]
                        };
                        self.send(Command::Input(InputEvent::Text {
                            text: String::from_utf16(&units)?,
                        }));
                    }
                }
            }
            WM_CHAR | WM_SYSCHAR => {} // Ordinary translated chars would duplicate physical keys.
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
            | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL => self.mouse(msg, w, l)?,
            WM_SETCURSOR => {
                let mut p = POINT::default();
                unsafe {
                    GetCursorPos(&mut p)?;
                    let _ = ScreenToClient(self.hwnd, &mut p);
                }
                let cursor = if l.0 as u16 as u32 == HTCLIENT
                    && self.commands.is_some()
                    && self.rect().fractions(p.x as f64, p.y as f64).is_some()
                {
                    self.cursor.as_ref().map(|c| c.handle())
                } else {
                    None
                };
                unsafe {
                    SetCursor(Some(cursor.unwrap_or(LoadCursorW(None, IDC_ARROW)?)));
                }
                return Ok(Some(LRESULT(1)));
            }
            WM_PAINT if self.commands.is_some() => {
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                if let Ok(mut s) = self.settings.lock() {
                    s.repaint = true;
                }
                self.send(Command::Redraw);
            }
            WM_ERASEBKGND if self.commands.is_some() => return Ok(Some(LRESULT(1))),
            WM_CLOSE => {
                self.closing = true;
                self.cancel_connect.store(true, Ordering::Release);
                self.release();
                self.send(Command::Disconnect);
                self.stop.store(true, Ordering::Release);
                // Keep HWND alive until the presentation worker has exited. WM_TIMER
                // polls completion without joining a running thread on the UI thread.
                if self.worker.is_none() {
                    unsafe {
                        DestroyWindow(self.hwnd)?;
                    }
                }
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                return Ok(Some(LRESULT(0)));
            }
            _ => return Ok(None),
        }
        Ok(Some(LRESULT(0)))
    }
}
fn mode_name(mode: KeyMode) -> &'static str {
    match mode {
        KeyMode::MacShortcuts => "Mac shortcuts",
        KeyMode::Exact => "Exact keys",
    }
}
fn append(menu: HMENU, id: usize, label: &str) -> Result<()> {
    unsafe {
        AppendMenuW(menu, MF_STRING, id, PCWSTR(wide(label).as_ptr()))?;
    }
    Ok(())
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(l.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        return LRESULT(1);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<App>;
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
    }
    if !ptr.is_null() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Win32 can synchronously reenter during layout/focus changes; never alias &mut App.
            if let Ok(mut app) = unsafe { &*ptr }.try_borrow_mut() {
                app.hwnd = hwnd;
                app.dispatch(msg, w, l)
            } else if matches!(
                msg,
                WM_LBUTTONDOWN
                    | WM_LBUTTONUP
                    | WM_RBUTTONDOWN
                    | WM_RBUTTONUP
                    | WM_SYSKEYDOWN
                    | WM_SYSKEYUP
                    | WM_SYSCHAR
            ) {
                Ok(Some(LRESULT(0)))
            } else {
                Ok(None)
            }
        }));
        match result {
            Ok(Ok(Some(r))) => return r,
            Ok(Err(e)) => {
                tracing::error!("Win32 message {msg}: {e:#}");
                if msg == WM_COMMAND {
                    error(hwnd, &format!("{e:#}"));
                }
                return LRESULT(0);
            }
            Err(_) => {
                tracing::error!("panic contained at Win32 message {msg}");
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let c = unsafe { &*(l.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, c.lpCreateParams as isize);
        }
        return LRESULT(1);
    }
    let parent = HWND(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut _);
    if msg == WM_COMMAND {
        unsafe {
            let _ = PostMessageW(Some(parent), WM_COMMAND, w, l);
        }
        return LRESULT(0);
    }
    if msg == WM_CLOSE {
        unsafe {
            let _ = PostMessageW(Some(parent), WM_COMMAND, WPARAM(DIALOG_CANCEL), LPARAM(0));
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
struct WindowLifetime<'a> {
    hwnd: HWND,
    app: &'a RefCell<App>,
}
impl Drop for WindowLifetime<'_> {
    fn drop(&mut self) {
        let worker = {
            let mut a = self.app.borrow_mut();
            a.stop.store(true, Ordering::Release);
            a.cancel_connect.store(true, Ordering::Release);
            a.release();
            a.send(Command::Disconnect);
            a.commands.take();
            a.hook.take();
            a.worker.take()
        };
        // Normal WM_CLOSE already waited asynchronously. Only exceptional exits
        // reach this with a running worker; preserve HWND lifetime through cleanup.
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
pub fn run(options: Options) -> Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let directory = identity::default_directory()?;
    let (tx, rx) = mpsc::channel();
    let mut app = Box::new(RefCell::new(App {
        hwnd: HWND::default(),
        directory,
        options,
        notify: Notify { tx, hwnd: 0 },
        rx,
        stop: Arc::new(AtomicBool::new(false)),
        list: HWND::default(),
        manual: HWND::default(),
        status: HWND::default(),
        children: vec![],
        rows: vec![],
        found: vec![],
        saved: vec![],
        store_busy: false,
        store_writing: false,
        lookup_id: 0,
        lookup_pending: false,
        dialog: None,
        dialog_id: 0,
        refresh_id: 0,
        menu_open: false,
        menu_exiting: false,
        pending_catalog: None,
        worker: None,
        input_epoch: Arc::new(AtomicU32::new(0)),
        commands: None,
        generation: 0,
        settings: Arc::new(Mutex::new(Settings {
            size: [1280, 720],
            fit: true,
            repaint: true,
            dpi: 1.,
        })),
        capture: Arc::new(AtomicBool::new(false)),
        capture_on_frame: false,
        hook: None,
        keyboard: Keyboard::default(),
        host: None,
        sources: vec![],
        source: String::new(),
        source_menu: HMENU::default(),
        keys_menu: HMENU::default(),
        view_menu: HMENU::default(),
        frame: [0, 0],
        cursor_shape: None,
        cursor_rgba: None,
        cursor: None,
        cursor_scale: [0., 0.],
        xy: [0.5, 0.5],
        buttons: 0,
        resize_at: None,
        show_stats: false,
        stats: serde_json::Value::Null,
        ime: false,
        ime_high: None,
        unicode_packet: false,
        closing: false,
        cancel_connect: Arc::new(AtomicBool::new(false)),
    }));
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            hInstance: instance.into(),
            lpszClassName: w!("SillViewer"),
            lpfnWndProc: Some(wndproc),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "register viewer window");
        let dialog = WNDCLASSW {
            lpszClassName: w!("SillViewerDialog"),
            lpfnWndProc: Some(dialog_proc),
            ..class
        };
        ensure!(RegisterClassW(&dialog) != 0, "register pairing dialog");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("SillViewer"),
            w!("Sill Viewer — Hosts"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1000,
            720,
            None,
            None,
            Some(instance.into()),
            Some((&mut *app as *mut RefCell<App>).cast()),
        )?;
        let _lifetime = WindowLifetime { hwnd, app: &app };
        {
            let mut a = app.borrow_mut();
            a.hwnd = hwnd;
            a.notify.hwnd = hwnd.0 as usize;
            a.init()?;
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let mut msg = MSG::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0).0;
            if result == 0 {
                break;
            }
            ensure!(result != -1, "GetMessageW failed");
            let dialog = app.borrow().dialog.as_ref().map(|d| d.hwnd);
            if dialog.is_some_and(|d| IsDialogMessageW(d, &msg).as_bool()) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    app.borrow().stop.store(true, Ordering::Release);
    Ok(())
}
