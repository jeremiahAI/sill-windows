//! Native Win32 shell. TLS/decode/presentation run together off the UI thread.
mod cursor;
pub mod drive;
mod effects;
mod hook;
mod render;
mod ui;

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
type LiveLink = session::Prepared;
use sill_core::payloads::{CursorShape, InputEvent, PointerAction, StreamSource};
use std::{
    cell::RefCell,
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
        System::{DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW},
        UI::{
            Controls::*, HiDpi::*, Input::Ime::*, Input::KeyboardAndMouse::*,
            Shell::SetWindowSubclass, WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CAPTURE_READY: u32 = WM_APP + 21;
const MENU_DONE: u32 = WM_APP + 22;
const EVENT_MESSAGE: u32 = WM_APP + 1;
pub(super) const KEY_MESSAGE: u32 = WM_APP + 2;
// Read-only driver handshake: bit 0 = frame ready, bit 1 = captured, bit 2 = exact keys.
pub(super) const INPUT_STATE_MESSAGE: u32 = WM_APP + 3;
const CONNECT: usize = 100;
const REMOVE: usize = 101;
const HOST_KEYS: usize = 102;
const HOST_SHORTCUTS: usize = 112;
const HOST_EXACT: usize = 113;
const LIST: usize = 103;
const MANUAL: usize = 104;
const RECONNECT: usize = 105;
const CLOSE: usize = 106;
const FULLSCREEN: usize = 107;
const CAPTURE: usize = 108;
const SOURCE_PICKER: usize = 109;
const CONNECT_WINDOW: usize = 110;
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
const SS_CENTER: u32 = 1;
const SS_RIGHT: u32 = 2;
const TILE_BASE: usize = 10000;
const DIALOG_OK: usize = 300;
const DIALOG_CANCEL: usize = 301;

unsafe fn smsg(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_SETFONT {
        effects::defer(move || unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                SendMessageW(hwnd, msg, Some(w), Some(l));
            }
        });
        LRESULT(0)
    } else {
        unsafe { SendMessageW(hwnd, msg, Some(w), Some(l)) }
    }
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
    let text = wide(s);
    effects::defer(move || unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
        }
    });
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

pub use crate::options::Options;
#[derive(Clone, Copy)]
struct Settings {
    size: [u32; 2],
    fit: bool,
    repaint: bool,
    dpi: f64,
}
struct RefreshedHosts {
    saved: Vec<SavedHost>,
    local: Vec<std::net::IpAddr>,
    own: Option<String>,
}
enum UiEvent {
    Found(Vec<Found>),
    Paired(u64, std::result::Result<Box<(SavedHost, LiveLink)>, String>),
    Refreshed(u64, std::result::Result<RefreshedHosts, String>),
    Stored(std::result::Result<(), String>),
    Resolved(u64, Endpoint, std::result::Result<SavedHost, String>),
    Session(u64, Event),
    Ended(u64, String, bool),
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
    address: Option<HWND>,
    connect: HWND,
    busy: bool,
    id: u64,
    address_error: HWND,
    title: HWND,
}
struct App {
    hwnd: HWND,
    is_stream: bool,
    streams: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    requests: Arc<crate::instance::Inbox<Options>>,
    request_options: Option<Options>,
    toolbar: Vec<HWND>,
    toolbar_panel: HWND,
    tooltip: HWND,
    tooltip_names: Vec<Vec<u16>>,
    theme: ui::Theme,
    grid: HWND,
    tiles: Vec<HWND>,
    hover: Vec<f64>,
    scroll: i32,
    empty: HWND,
    toolbar_seen: Instant,
    toolbar_visible: bool,
    fullscreen_restore: Option<RECT>,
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
    lookup: crate::address::Lookup,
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
    menu_bar: HMENU,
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
    /// Last left press forwarded to the host, in frame fractions: the IME's stand-in caret.
    ime_at: Option<[f64; 2]>,
    unicode_packet: bool,
    closing: bool,
    cancel_connect: Arc<AtomicBool>,
}
impl App {
    fn frame_path(&self) -> PathBuf {
        self.directory.join(if self.is_stream {
            format!(
                "stream-frame-m2-{}.json",
                self.host
                    .as_ref()
                    .map(|h| h.id.as_str())
                    .unwrap_or("address")
            )
        } else {
            "connect-frame-m2.json".into()
        })
    }
    fn save_frame(&self) {
        unsafe {
            if self.fullscreen_restore.is_some()
                || IsZoomed(self.hwnd).as_bool()
                || IsIconic(self.hwnd).as_bool()
            {
                return;
            }
            let mut r = RECT::default();
            if GetWindowRect(self.hwnd, &mut r).is_ok() {
                let _ = std::fs::write(
                    self.frame_path(),
                    serde_json::to_vec(&[
                        r.left,
                        r.top,
                        (r.right - r.left) * 96 / self.theme.dpi as i32,
                        (r.bottom - r.top) * 96 / self.theme.dpi as i32,
                    ])
                    .unwrap(),
                );
            }
        }
    }
    fn restore_frame(&self) {
        if let Ok(bytes) = std::fs::read(self.frame_path())
            && let Ok([x, y, w, h]) = serde_json::from_slice::<[i32; 4]>(&bytes)
        {
            unsafe {
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
                if GetMonitorInfoW(monitor, &mut info).as_bool() {
                    let r = info.rcWork;
                    let mut dpi = self.theme.dpi;
                    let mut y_dpi = dpi;
                    let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut y_dpi);
                    let (w, h) = crate::design::restored_size(
                        [w, h],
                        [r.right - r.left, r.bottom - r.top],
                        dpi,
                        self.is_stream,
                    );
                    let hwnd = self.hwnd;
                    let x = x.clamp(r.left, (r.right - w).max(r.left));
                    let y = y.clamp(r.top, (r.bottom - h).max(r.top));
                    effects::defer(move || {
                        // Move monitors first. Apply the saved size after WM_DPICHANGED's
                        // suggested rectangle, so it cannot overwrite the restored DIP size.
                        let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER);
                        let _ = effects::position(hwnd, None, x, y, w, h, SWP_NOZORDER);
                    });
                }
            }
        }
    }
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
                WS_CHILD
                    | WS_VISIBLE
                    | if class.to_string().unwrap_or_default() == "BUTTON" {
                        WINDOW_STYLE(BS_OWNERDRAW as u32)
                    } else {
                        WINDOW_STYLE(0)
                    }
                    | style,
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
            if class.to_string().is_ok_and(|name| name == "BUTTON") {
                let _ = SetWindowSubclass(hwnd, Some(ui::single_click_button), 2, 0);
            }
            let font = self.theme.body;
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
        self.manual = self.child(w!("BUTTON"), "＋ Add by Address…", WS_TABSTOP, MANUAL)?;
        self.child(w!("BUTTON"), "Connect", WS_TABSTOP, CONNECT)?;
        self.child(w!("BUTTON"), "Forget", WS_TABSTOP, REMOVE)?;
        self.child(w!("BUTTON"), "Shortcuts / Exact", WS_TABSTOP, HOST_KEYS)?;
        self.status = self.child(
            w!("STATIC"),
            "Looking for devices on this network…",
            WINDOW_STYLE(0),
            0,
        )?;
        self.child(w!("STATIC"), "Connect to a device", WINDOW_STYLE(0), 0)?;
        unsafe {
            SetTimer(Some(self.hwnd), 1, 25, None);
        }
        if self.is_stream {
            self.hook = Some(hook::Hook::install(
                self.hwnd,
                self.capture.clone(),
                self.input_epoch.clone(),
            )?);
            for child in &self.children {
                unsafe {
                    let _ = effects::show(*child, SW_HIDE);
                }
            }
            return Ok(());
        }
        for i in [0, 2, 3, 4, 6] {
            unsafe {
                let _ = effects::show(self.children[i], SW_HIDE);
            }
        }
        let surface = ui::Surface {
            parent: self.hwnd,
            theme: ui::Theme::new(ui::system_dark(), self.theme.dpi),
            always_dark: false,
            toolbar: false,
            grid: true,
            placements: vec![],
        };
        self.grid = unsafe {
            ui::create_surface(
                surface,
                WINDOW_EX_STYLE(0),
                w!("SillSurface"),
                w!("Devices"),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(self.hwnd),
                None,
                Some(GetModuleHandleW(None)?.into()),
            )?
        };
        let length = self.children.len();
        self.empty = self.child(w!("BUTTON"), "Add by Address…", WS_TABSTOP, MANUAL)?;
        self.children.truncate(length);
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
        if !self.is_stream && self.children.len() >= 7 {
            let d = |n| self.theme.d(n);
            unsafe {
                effects::move_window(
                    self.manual,
                    r.right - d(202.),
                    d(28.),
                    d(174.),
                    d(32.),
                    true,
                )?;
                effects::move_window(self.status, d(28.), d(62.), r.right - d(56.), d(22.), true)?;
                effects::move_window(
                    self.grid,
                    0,
                    d(100.),
                    r.right,
                    (r.bottom - d(100.)).max(1),
                    true,
                )?;
                effects::move_window(
                    self.empty,
                    (r.right - d(156.)) / 2,
                    (r.bottom / 2 + d(118.)).min(r.bottom - d(44.)),
                    d(156.),
                    d(32.),
                    true,
                )?;
                let _ = effects::show(
                    self.empty,
                    if self.rows.is_empty() {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                );
                let _ = effects::show(
                    self.grid,
                    if self.rows.is_empty() {
                        SW_HIDE
                    } else {
                        SW_SHOW
                    },
                );
                let content = if self.rows.is_empty() {
                    0
                } else {
                    crate::design::tile_rect(self.rows.len() - 1, r.right, self.theme.dpi, 0).y
                        + d(168.)
                };
                self.scroll = self.scroll.clamp(0, (content - r.bottom).max(0));
                let info = SCROLLINFO {
                    cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                    fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                    nMin: 0,
                    nMax: (content - 1).max(0),
                    nPage: r.bottom.max(0) as u32,
                    nPos: self.scroll,
                    ..Default::default()
                };
                SetScrollInfo(self.hwnd, SB_VERT, &info, true);
                let mut actual = RECT::default();
                GetClientRect(self.hwnd, &mut actual)?;
                if actual.right != r.right {
                    return self.layout();
                }
                for (i, h) in self.tiles.iter().enumerate() {
                    let t = crate::design::tile_rect(i, r.right, self.theme.dpi, self.scroll);
                    effects::move_window(*h, t.x, t.y - d(100.), t.width, t.height, true)?;
                }
                let _ = InvalidateRect(Some(self.hwnd), None, true);
            }
        }
        if self.is_stream {
            self.layout_toolbar(
                self.toolbar_visible && self.commands.is_some() && self.frame != [0, 0],
            )?;
            self.layout_state()?;
        }
        unsafe {
            let _ = RedrawWindow(
                Some(self.hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ALLCHILDREN,
            );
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
            let result = store.load().map(|saved| RefreshedHosts {
                saved,
                local: discovery::local_addresses(),
                own: identity::local_host_fingerprint(),
            });
            notify.send(UiEvent::Refreshed(id, result.map_err(|e| format!("{e:#}"))));
        });
        Ok(())
    }
    fn refreshed(
        &mut self,
        saved: Vec<SavedHost>,
        local: Vec<std::net::IpAddr>,
        own: Option<String>,
    ) -> Result<()> {
        let focused = self.tiles.contains(&unsafe { GetFocus() });
        let selected = self.selected().map(|r| (r.id.clone(), r.name.clone()));
        self.rows = discovery::merge_with_identity(
            &saved,
            &self.found,
            None,
            &local,
            self.options.dev_self,
            own.as_deref(),
        );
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
            let state = crate::design::state_line(
                r.nearby,
                saved
                    .iter()
                    .find(|h| Some(&h.id) == r.id.as_ref())
                    .and_then(|h| h.last_connected),
                sill_core::wire::now(),
            );
            let label = format!(
                "{}  ·  {:?}  ·  {}  ·  {}  ·  {}",
                r.name,
                r.os,
                r.addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                state,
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
        set_text(
            self.status,
            &match self.rows.len() {
                0 => "Looking for devices on this network…".into(),
                1 => "1 device".into(),
                n => format!("{n} devices"),
            },
        );
        self.saved = saved;
        for h in std::mem::take(&mut self.tiles) {
            unsafe {
                let _ = effects::destroy(h);
            }
        }
        self.hover = vec![0.; self.rows.len()];
        for (i, row) in self.rows.iter().enumerate() {
            let state = crate::design::state_line(
                row.nearby,
                self.saved
                    .iter()
                    .find(|h| Some(&h.id) == row.id.as_ref())
                    .and_then(|h| h.last_connected),
                sill_core::wire::now(),
            );
            let label = format!("{}, {}", row.name, state);
            let tile = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    PCWSTR(wide(&label).as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                    0,
                    1,
                    1,
                    Some(self.grid),
                    Some(HMENU((TILE_BASE + i) as *mut _)),
                    Some(GetModuleHandleW(None)?.into()),
                    None,
                )?
            };
            unsafe {
                let _ = SetWindowSubclass(tile, Some(ui::single_click_button), 2, 0);
            }
            self.tiles.push(tile);
        }
        self.layout()?;
        if focused {
            let index = unsafe { smsg(self.list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
            if index >= 0 {
                self.select_tile(index as usize, true)?;
            } else {
                unsafe {
                    let _ = effects::focus(Some(self.manual));
                }
            }
        }
        if let Some(host) = self.options.host.take() {
            self.request_options = Some(self.options.take_request());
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
                let id = self.lookup.begin();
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
        let row = self
            .selected()
            .context("Select a host or enter an address")?;
        if let Some(mut h) = self
            .saved
            .iter()
            .find(|h| Some(&h.id) == row.id.as_ref())
            .cloned()
        {
            h.discovered = row.addresses.clone();
            self.start(h)
        } else {
            let endpoint = row
                .addresses
                .first()
                .context("host has no address")?
                .clone();
            let plain = row.door != discovery::Door::PairingRequired;
            self.open_add(Some(endpoint))?;
            if plain {
                self.dialog_ok()?;
            }
            Ok(())
        }
    }
    fn start(&mut self, host: SavedHost) -> Result<()> {
        self.start_live(host, None)
    }
    fn start_live(&mut self, host: SavedHost, live: Option<LiveLink>) -> Result<()> {
        if !self.is_stream {
            let mut options = self
                .request_options
                .take()
                .unwrap_or_else(|| self.options.clone());
            options.host = None;
            let streams = self.streams.clone();
            let worker = std::thread::spawn(move || {
                if let Err(e) = run_window(options, Some((host, live)), streams) {
                    tracing::error!("stream window: {e:#}");
                }
            });
            let mut workers = self.streams.lock().unwrap();
            workers.retain(|w| !w.is_finished());
            workers.push(worker);
            return Ok(());
        }
        ensure!(
            self.commands.is_none() && self.dialog.is_none(),
            "already connecting or a dialog is open"
        );
        tracing::info!(host = %host.id, source = ?self.options.source, "starting stream session");
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }

        while self.children.len() > 7 {
            if let Some(h) = self.children.pop() {
                unsafe {
                    let _ = effects::destroy(h);
                }
            }
        }
        self.release();
        self.cancel_connect = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.commands = Some(tx);
        self.host = Some(host.clone());
        self.frame = [0, 0];
        self.ime_at = None;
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
                let _ = effects::show(*c, SW_HIDE);
            }
        }
        self.menus()?;
        self.make_toolbar()?;
        self.child(
            w!("STATIC"),
            &format!("Connecting to {}…", host.name),
            WINDOW_STYLE(SS_CENTER as u32),
            0,
        )?;
        self.child(w!("STATIC"), "", WINDOW_STYLE(SS_CENTER), 0)?;
        self.child(w!("BUTTON"), "Cancel", WS_TABSTOP, CLOSE)?;
        self.child(w!("STATIC"), "", WINDOW_STYLE(0), 0)?;
        self.update_theme()?;
        self.layout_state()?;
        if self.options.fullscreen && self.fullscreen_restore.is_none() {
            self.fullscreen()?;
        }
        // Deferred geometry will deliver WM_SIZE with App available.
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
                    let rt = network_runtime();
                    rt.block_on(async {
                        let store = HostStore::new(&directory);
                        let id = identity::load(&directory)?;
                        let mut host = host;
                        let mut endpoints=host.endpoints();
                        if live.is_none() && let Ok(found)=tokio::task::spawn_blocking(||discovery::browse(Duration::from_secs(1))).await?
                            && let Some(row)=discovery::merge(&[host.clone()],&found,None,&[],true).into_iter().find(|r|r.id.as_deref()==Some(&host.id)) {endpoints=row.addresses;}

                        if cancel_connect.load(Ordering::Acquire){return Ok(());}
                        let (link, endpoint) = if let Some(link) = live {
                            (link, host.last_worked.clone().context("connected endpoint missing")?)
                        } else {
                            let connecting=tokio::time::timeout(Duration::from_secs(20), async {
                                let (link,endpoint) = session::connect(&id,&endpoints,host.pin()?).await?;
                                Ok::<_,anyhow::Error>((session::prepare(link).await?,endpoint))
                            });tokio::pin!(connecting);
                            loop{tokio::select!{
                                result=&mut connecting=>break result.map_err(|_| anyhow::anyhow!("The connection timed out. Check the address and try again."))??,
                                _=tokio::time::sleep(Duration::from_millis(50))=>{if cancel_connect.load(Ordering::Acquire){return Ok(());}}
                            }}
                        };
                        host.last_worked = Some(endpoint);
                        let prepared = link;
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
                            initial_messages: prepared.messages,
                            width: viewport.width,
                            height: viewport.height,
                            scale: viewport.scale.unwrap_or(1.),
                            ..Default::default()
                        };
                        session::run_interactive(
                            prepared.link,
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
            let pairing_needed = matches!(&result, Ok(Err(e)) if e.is::<session::PairingNeeded>());
            let reason = match result {
                Ok(Ok(())) => "Disconnected".into(),
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "Session worker panicked; see viewer.log".into(),
            };
            tracing::info!("session ended: {reason}");
            notify.send(UiEvent::Ended(generation, reason, pairing_needed));
        }));
        Ok(())
    }
    fn fullscreen(&mut self) -> Result<()> {
        unsafe {
            if let Some(r) = self.fullscreen_restore.take() {
                effects::style(
                    self.hwnd,
                    (WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPCHILDREN).0 as isize,
                );
                effects::position(
                    self.hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED | SWP_NOZORDER,
                )?;
                self.layout()?;
                return Ok(());
            }
            let mut previous = RECT::default();
            GetWindowRect(self.hwnd, &mut previous)?;
            self.fullscreen_restore = Some(previous);
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info).as_bool(),
                "monitor info"
            );
            effects::style(
                self.hwnd,
                (WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN).0 as isize,
            );
            effects::position(
                self.hwnd,
                None,
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right - info.rcMonitor.left,
                info.rcMonitor.bottom - info.rcMonitor.top,
                SWP_FRAMECHANGED | SWP_NOZORDER,
            )?;
            self.layout()?;
            Ok(())
        }
    }
    fn menus(&mut self) -> Result<()> {
        unsafe {
            let old = self.menu_bar;
            let bar = CreateMenu()?;
            let connection = CreatePopupMenu()?;
            append(connection, CONNECT_WINDOW, "Connect to a Device…\tCtrl+K")?;
            append(connection, DISCONNECT, "Disconnect")?;
            append(connection, CAD, "Ctrl+Alt+Del")?;
            append(connection, SEND_KEYS, "Send keys…")?;
            self.keys_menu = CreatePopupMenu()?;
            append(self.keys_menu, MAC, "Shortcuts")?;
            append(self.keys_menu, EXACT, "Exact")?;
            self.view_menu = CreatePopupMenu()?;
            append(self.view_menu, FIT, "Fit")?;
            append(self.view_menu, ONE, "1:1")?;
            append(self.view_menu, STATS, "Show stats")?;
            append(
                self.view_menu,
                CAPTURE,
                "Capture keyboard (Ctrl+left-Alt releases)",
            )?;
            append(self.view_menu, FULLSCREEN, "Full screen")?;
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
            effects::set_menu(self.hwnd, None)?;
            self.menu_bar = bar;
            if !old.is_invalid() {
                DestroyMenu(old)?;
            }
            self.catalog(serde_json::Value::Null)?;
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
            let _ = CheckMenuRadioItem(
                self.source_menu,
                FIT as u32,
                ONE as u32,
                if fit { FIT } else { ONE } as u32,
                MF_BYCOMMAND.0,
            );
            CheckMenuItem(
                self.source_menu,
                STATS as u32,
                (MF_BYCOMMAND
                    | if self.show_stats {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    })
                .0,
            );
        }
    }
    fn title(&self) {
        let name = self
            .host
            .as_ref()
            .map(|h| h.name.as_str())
            .unwrap_or("Connect");
        let title = if self.show_stats && self.host.is_some() {
            format!(
                "{} — {:.1} fps — {} — decode {:.2}/{:.2} ms p50/p95 — keyboard {}",
                name,
                self.stats["fps_presented"].as_f64().unwrap_or(0.),
                self.stats["decoder"].as_str().unwrap_or("connecting"),
                self.stats["decode_ms_p50"].as_f64().unwrap_or(0.),
                self.stats["decode_ms_p95"].as_f64().unwrap_or(0.),
                if self.capture.load(Ordering::Acquire) {
                    "captured"
                } else {
                    "released"
                }
            )
        } else {
            name.into()
        };
        set_text(self.hwnd, &title);
        if let Some(capture) = self.toolbar.get(3) {
            set_text(
                *capture,
                if self.capture.load(Ordering::Acquire) {
                    "Release keyboard (Ctrl+left-Alt releases)"
                } else {
                    "Capture keyboard (Ctrl+left-Alt releases)"
                },
            );
        }
        for h in &self.toolbar {
            unsafe {
                let _ = InvalidateRect(Some(*h), None, false);
            }
        }
        if let Some(rtt) = self.toolbar.get(5) {
            let ms = self.stats["rtt_ms"].as_i64().unwrap_or(-1);
            set_text(
                *rtt,
                &if ms >= 0 {
                    format!("Round-trip latency: {ms} ms")
                } else {
                    "Round-trip latency unknown".into()
                },
            );
        }
    }
    fn make_toolbar(&mut self) -> Result<()> {
        for h in std::mem::take(&mut self.toolbar) {
            unsafe {
                let _ = effects::destroy(h);
            }
        }
        unsafe {
            if !self.toolbar_panel.is_invalid() {
                let _ = effects::destroy(self.toolbar_panel);
            }
            if !self.tooltip.is_invalid() {
                let _ = effects::destroy(self.tooltip);
            }
        }
        let old_names = std::mem::take(&mut self.tooltip_names);
        effects::defer(move || drop(old_names));
        let surface = ui::Surface {
            parent: self.hwnd,
            theme: ui::Theme::new(true, self.theme.dpi),
            always_dark: true,
            toolbar: true,
            grid: false,
            placements: vec![],
        };
        self.toolbar_panel = unsafe {
            ui::create_surface(
                surface,
                WS_EX_NOACTIVATE,
                w!("SillSurface"),
                w!("Stream controls"),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(self.hwnd),
                None,
                Some(GetModuleHandleW(None)?.into()),
            )?
        };
        self.tooltip = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                TOOLTIPS_CLASSW,
                None,
                WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP),
                0,
                0,
                0,
                0,
                Some(self.hwnd),
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        for (label, id) in [
            ("Source ▾", SOURCE_PICKER),
            ("Shortcuts", MAC),
            ("Exact", EXACT),
            ("Capture keyboard (Ctrl+left-Alt releases)", CAPTURE),
            ("Full screen", FULLSCREEN),
            ("Round-trip latency", 0),
            ("Disconnect", DISCONNECT),
        ] {
            let h = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("BUTTON"),
                    PCWSTR(wide(label).as_ptr()),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                    0,
                    1,
                    1,
                    Some(self.toolbar_panel),
                    Some(HMENU(id as *mut _)),
                    Some(GetModuleHandleW(None)?.into()),
                    None,
                )?
            };
            unsafe {
                let _ = SetWindowSubclass(h, Some(ui::toolbar_button), 1, self.hwnd.0 as usize);
                // The common control owns a copy of the text after TTM_ADDTOOLW.
                self.tooltip_names.push(wide(label));
                let name = self.tooltip_names.last_mut().unwrap();
                let tool = TTTOOLINFOW {
                    cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
                    uFlags: TTF_IDISHWND | TTF_SUBCLASS,
                    hwnd: self.toolbar_panel,
                    uId: h.0 as usize,
                    lpszText: windows::core::PWSTR(name.as_mut_ptr()),
                    ..Default::default()
                };
                ensure!(
                    smsg(
                        self.tooltip,
                        TTM_ADDTOOLW,
                        WPARAM(0),
                        LPARAM((&tool as *const TTTOOLINFOW) as isize),
                    )
                    .0 != 0,
                    "register toolbar tooltip"
                );
            }
            self.toolbar.push(h);
        }
        self.toolbar_seen = Instant::now();
        self.toolbar_visible = true;
        self.toolbar_visible = false;
        self.layout_toolbar(false)
    }

    fn show_toolbar(&mut self, visible: bool) -> Result<()> {
        if visible != self.toolbar_visible {
            self.toolbar_visible = visible;
            unsafe {
                let _ = effects::show(
                    self.toolbar_panel,
                    if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                );
            }
        }
        Ok(())
    }

    fn layout_toolbar(&self, visible: bool) -> Result<()> {
        if self.toolbar_panel.is_invalid() {
            return Ok(());
        }
        let mut r = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut r)?;
        }
        let d = |n| self.theme.d(n);
        let widths = [78, 78, 56, 28, 28, 74, 28];
        let total = d(428.);
        let mut x = d(12.);
        unsafe {
            effects::move_window(
                self.toolbar_panel,
                (r.right - total) / 2,
                d(8.),
                total,
                d(44.),
                true,
            )?;
            let region = CreateRoundRectRgn(0, 0, total + 1, d(44.) + 1, d(44.), d(44.));
            if SetWindowRgn(self.toolbar_panel, Some(region), true) == 0 {
                let _ = DeleteObject(region.into());
            }
            for (i, (h, width)) in self.toolbar.iter().zip(widths).enumerate() {
                effects::move_window(*h, x, d(8.), d(width as f64), d(28.), true)?;
                x += d(width as f64 + if i == 0 { 14. } else { 4. });
            }
            let _ = effects::show(
                self.toolbar_panel,
                if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
            );
        }
        Ok(())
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
            let _ = effects::release_capture(self.hwnd);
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
            let hwnd = self.hwnd;
            effects::defer(move || unsafe {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(Some(hwnd));
                let _ = PostMessageW(Some(hwnd), CAPTURE_READY, WPARAM(0), LPARAM(0));
            });
        }
        Ok(())
    }
    fn capture_ready(&mut self) -> Result<()> {
        if self.commands.is_some()
            && self.frame != [0, 0]
            && !self.closing
            && self.dialog.is_none()
            && unsafe { GetForegroundWindow() } == self.hwnd
            && unsafe { GetFocus() } == self.hwnd
            && !self.capture.load(Ordering::Acquire)
        {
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
    /// Anchor the IME's composition and candidate windows to the stand-in caret: the last
    /// left press sent to the host, else the pointer. The protocol carries no remote caret.
    fn place_ime(&self) {
        if !self.is_stream || self.commands.is_none() {
            return;
        }
        let view = self.settings.lock().map(|s| s.size).unwrap_or([0, 0]);
        let scale = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f64 / 96.;
        let at = self.ime_at.unwrap_or(self.xy);
        let Some(a) = crate::interaction::ime_anchor(view, self.rect(), at, scale) else {
            return;
        };
        let [left, top, right, bottom] = a.exclude;
        unsafe {
            let himc = ImmGetContext(self.hwnd);
            if himc.0.is_null() {
                return;
            }
            let composition = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: POINT { x: a.x, y: a.y },
                rcArea: RECT::default(),
            };
            let placed = ImmSetCompositionWindow(himc, &composition).as_bool();
            let mut candidates = 0;
            for index in 0..4 {
                let candidate = CANDIDATEFORM {
                    dwIndex: index,
                    dwStyle: CFS_EXCLUDE,
                    ptCurrentPos: POINT { x: left, y: bottom },
                    rcArea: RECT {
                        left,
                        top,
                        right,
                        bottom,
                    },
                };
                candidates += ImmSetCandidateWindow(himc, &candidate).as_bool() as u32;
            }
            let _ = ImmReleaseContext(self.hwnd, himc);
            tracing::debug!(x = a.x, y = a.y, exclude = ?a.exclude, ?at, ?view, scale, placed, candidates, "ime anchor");
        }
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
    fn open_add(&mut self, endpoint: Option<Endpoint>) -> Result<()> {
        self.make_dialog(endpoint, true)
    }
    fn open_dialog(&mut self, endpoint: Option<Endpoint>) -> Result<()> {
        self.make_dialog(endpoint, false)
    }
    fn make_dialog(&mut self, endpoint: Option<Endpoint>, adding: bool) -> Result<()> {
        if let Some(d) = &self.dialog {
            unsafe {
                let _ = effects::foreground(d.hwnd);
            }
            return Ok(());
        }
        self.release();
        self.dialog_id += 1;
        let dark = self.is_stream || ui::system_dark();
        let dpi = self.theme.dpi;
        let surface = ui::Surface {
            parent: self.hwnd,
            theme: ui::Theme::new(dark, dpi),
            always_dark: self.is_stream,
            toolbar: false,
            grid: false,
            placements: vec![],
        };
        let px = |n| crate::design::px(n as f64, dpi);
        let title = if adding { "Add a device" } else { "Send keys" };
        let mut frame = ui::rect(0, 0, px(420), px(if adding { 336 } else { 188 }));
        unsafe {
            AdjustWindowRectExForDpi(
                &mut frame,
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                false,
                WS_EX_DLGMODALFRAME,
                dpi,
            )?;
        }
        let client_width = 420 - (frame.right - frame.left - px(420)) * 96 / dpi as i32;
        // The 420-DIP frame includes native chrome; keep 24-DIP padding within its client area.
        let mut owner = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut owner)?;
        }
        let hwnd = unsafe {
            ui::create_surface(
                surface,
                WS_EX_DLGMODALFRAME,
                w!("SillViewerDialog"),
                PCWSTR(wide(title).as_ptr()),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
                (owner.left + owner.right - px(420)) / 2,
                (owner.top + owner.bottom - (frame.bottom - frame.top)) / 2,
                px(420),
                frame.bottom - frame.top,
                Some(self.hwnd),
                None,
                Some(GetModuleHandleW(None)?.into()),
            )?
        };
        let cleanup = ui::UnfinishedWindow(hwnd);
        ui::chrome(hwnd, dark);
        let control = |class: PCWSTR,
                       label: &str,
                       id: usize,
                       style: WINDOW_STYLE,
                       x,
                       y,
                       width,
                       height|
         -> Result<HWND> {
            let width = if width == 372 {
                client_width - 48
            } else if width == 352 {
                client_width - 68
            } else {
                width
            };
            let x = if x == 300 {
                client_width - 120
            } else if x == 292 {
                client_width - 128
            } else {
                x
            };
            let child = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    PCWSTR(wide(label).as_ptr()),
                    WS_CHILD | WS_VISIBLE | style,
                    px(x),
                    px(y),
                    px(width),
                    px(height),
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(GetModuleHandleW(None)?.into()),
                    None,
                )?
            };
            if unsafe { class.to_string() }.is_ok_and(|name| name == "BUTTON") {
                unsafe {
                    let _ = SetWindowSubclass(child, Some(ui::single_click_button), 2, 0);
                }
            }
            ui::with_surface(hwnd, |s| {
                s.placements
                    .push((child, ui::RectPlacement(x, y, width, height)))
            });
            Ok(child)
        };
        let title_control = control(w!("STATIC"), title, 309, WINDOW_STYLE(0), 24, 20, 372, 26)?;
        let field = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let address = if adding {
            control(
                w!("STATIC"),
                "Enter the address of a computer running Sill.",
                310,
                WINDOW_STYLE(0),
                24,
                44,
                372,
                22,
            )?;
            control(
                w!("STATIC"),
                "Address",
                313,
                WINDOW_STYLE(0),
                24,
                76,
                372,
                20,
            )?;
            let h = control(
                w!("EDIT"),
                &endpoint
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                303,
                field,
                34,
                106,
                352,
                20,
            )?;
            unsafe {
                smsg(
                    h,
                    EM_SETCUEBANNER,
                    WPARAM(1),
                    LPARAM(w!("192.168.1.20 or a sill: link").0 as isize),
                );
            }
            Some(h)
        } else {
            None
        };
        let address_error = control(w!("STATIC"), "", 306, WINDOW_STYLE(0), 24, 136, 372, 30)?;
        if adding {
            control(
                w!("STATIC"),
                "Pairing code",
                314,
                WINDOW_STYLE(0),
                24,
                140,
                260,
                20,
            )?;
            control(
                w!("STATIC"),
                "Optional",
                311,
                WINDOW_STYLE(SS_RIGHT as u32),
                300,
                140,
                96,
                20,
            )?;
        }
        let edit = control(
            w!("EDIT"),
            "",
            302,
            field,
            34,
            if adding { 172 } else { 66 },
            352,
            20,
        )?;
        if adding {
            unsafe {
                smsg(edit, EM_SETLIMITTEXT, WPARAM(64), LPARAM(0));
                smsg(
                    edit,
                    EM_SETCUEBANNER,
                    WPARAM(1),
                    LPARAM(w!("123 456 789 012").0 as isize),
                );
            }
        }
        let status = control(
            w!("STATIC"),
            "",
            305,
            WINDOW_STYLE(0),
            24,
            if adding { 202 } else { 98 },
            372,
            32,
        )?;
        if adding {
            control(
                w!("STATIC"),
                "Only needed the first time. Sill on the other computer shows it when you pair a new device.",
                312,
                WINDOW_STYLE(0),
                24,
                206,
                372,
                38,
            )?;
        }
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let y = if adding { 260 } else { 138 };
        control(w!("BUTTON"), "Cancel", DIALOG_CANCEL, button, 24, y, 92, 32)?;
        let connect = control(
            w!("BUTTON"),
            if adding { "Connect" } else { "Send" },
            DIALOG_OK,
            button,
            292,
            y,
            104,
            32,
        )?;
        ui::with_surface(hwnd, |s| s.layout());
        unsafe {
            let _ = effects::show(address_error, SW_HIDE);
            let _ = effects::show(status, SW_HIDE);
        }

        unsafe {
            let _ = effects::enable(
                connect,
                !adding || address.is_some_and(|h| !text(h).trim().is_empty()),
            );
        }
        std::mem::forget(cleanup);
        self.dialog = Some(Dialog {
            hwnd,
            edit,
            status,
            address,
            connect,
            busy: false,
            id: self.dialog_id,
            address_error,
            title: title_control,
        });
        unsafe {
            effects::defer(move || {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
            });
            let _ = effects::enable(self.hwnd, false);
            let _ = effects::focus(Some(address.unwrap_or(edit)));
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
        if let Some(address) = dialog.address {
            let action = crate::address::action(&text(address), &value);
            if let crate::address::Action::Invalid(message) = action {
                set_text(dialog.address_error, "");
                set_text(dialog.status, "");
                set_text(
                    if text(address).trim().is_empty() {
                        dialog.address_error
                    } else {
                        dialog.status
                    },
                    message,
                );
                unsafe {
                    let _ = PostMessageW(Some(dialog.hwnd), WM_APP + 20, WPARAM(0), LPARAM(0));
                }
                return Ok(());
            }
            dialog.busy = true;
            unsafe {
                let _ = effects::enable(dialog.edit, false);
                let _ = effects::enable(address, false);
            }
            set_text(dialog.address_error, "");
            set_text(dialog.status, "");
            set_text(dialog.connect, "Connecting…");
            unsafe {
                let _ = PostMessageW(Some(dialog.hwnd), WM_APP + 20, WPARAM(0), LPARAM(0));
            }
            unsafe {
                let _ = effects::enable(dialog.connect, false);
            }
            let directory = self.directory.clone();
            let notify = self.notify.clone();
            let serial = dialog.id;
            let found = self.found.clone();
            std::thread::spawn(move || {
                let result = (|| -> Result<(SavedHost, LiveLink)> {
                    let id = identity::load(&directory)?;
                    let store = HostStore::new(&directory);
                    network_runtime().block_on(async {
                        tokio::time::timeout(Duration::from_secs(20), async {
                            let mut host = match action {
                                crate::address::Action::Link(raw) => {
                                    crate::pair::by_link(&id, &raw, &store).await?
                                }
                                crate::address::Action::Pair { address, code } => {
                                    crate::pair::by_code(
                                        &id,
                                        &Endpoint::parse(&address)?,
                                        &code,
                                        &store,
                                    )
                                    .await?
                                }
                                crate::address::Action::Connect(address) => {
                                    match store.resolve_discovered(&address, &found) {
                                        Ok(host) => host,
                                        Err(_) => {
                                            // Ambiguous saved selectors must never become unpinned connections.
                                            let endpoint = Endpoint::parse(&address)?;
                                            let saved = store.load()?;
                                            ensure!(
                                                !saved.iter().any(|h| h
                                                    .name
                                                    .eq_ignore_ascii_case(&address)
                                                    || h.id.starts_with(&address)
                                                    || h.endpoints().contains(&endpoint)),
                                                "Address matches more than one saved host"
                                            );
                                            let (host, link) =
                                                crate::pair::plain(&id, &endpoint, &store).await?;
                                            return Ok((host, session::prepare(link).await?));
                                        }
                                    }
                                }
                                crate::address::Action::Invalid(_) => unreachable!(),
                            };
                            let (link, endpoint) =
                                session::connect(&id, &host.endpoints(), host.pin()?).await?;
                            host.last_worked = Some(endpoint);
                            Ok((host, session::prepare(link).await?))
                        })
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "The connection timed out. Check the address and try again."
                            )
                        })?
                    })
                })();
                notify.send(UiEvent::Paired(
                    serial,
                    result.map(Box::new).map_err(|e| format!("{e:#}")),
                ));
            });
        } else {
            let h = self.host.as_ref().context("not connected")?;
            self.events(input::chord(&value, h.os, h.key_mode)?);
            self.close_dialog();
        }
        Ok(())
    }
    fn close_dialog(&mut self) {
        if let Some(d) = self.dialog.take() {
            unsafe {
                let _ = effects::enable(self.hwnd, true);
                let _ = effects::destroy(d.hwnd);
            }
        }
    }
    fn store_busy(&mut self, busy: bool) {
        self.store_busy = busy;
        unsafe {
            let _ = effects::enable(self.manual, !busy);
        }
        for i in [2, 3, 4] {
            if let Some(hwnd) = self.children.get(i) {
                unsafe {
                    let _ = effects::enable(*hwnd, !busy);
                }
            }
        }
    }
    fn command(&mut self, id: usize, notification: usize) -> Result<()> {
        // Menu/driver commands use zero too; owner-drawn buttons must never act on BN_DOUBLECLICKED.
        if notification != BN_CLICKED as usize && !matches!(id, LIST | 302 | 303) {
            return Ok(());
        }
        if self.store_busy
            && (id >= TILE_BASE
                || matches!(
                    id,
                    CONNECT | REMOVE | HOST_KEYS | HOST_SHORTCUTS | HOST_EXACT | LIST | MANUAL
                ))
        {
            return Ok(());
        }
        match id {
            id if id >= TILE_BASE && id < TILE_BASE + self.tiles.len() => {
                self.select_tile(id - TILE_BASE, false)?;
                self.connect_selected()?;
            }
            CONNECT_WINDOW => {
                let hwnd = self.hwnd;
                effects::defer(move || {
                    if !crate::instance::focus() {
                        if let Err(e) = crate::instance::launch_viewer() {
                            error(hwnd, &format!("{e:#}"));
                        }
                    }
                });
            }
            MANUAL => self.open_add(None)?,
            SOURCE_PICKER => {
                self.release();
                self.menu_open = true;
                let hwnd = self.hwnd;
                let menu = self.source_menu;
                effects::defer(move || popup(hwnd, menu, None));
            }
            RECONNECT => {
                tracing::info!("Reconnect clicked");
                let result = self
                    .host
                    .clone()
                    .context("Reconnect has no saved host")
                    .and_then(|host| self.start(host));
                if let Err(e) = result {
                    let reason = format!("Reconnect failed: {e:#}");
                    tracing::error!("{reason}");
                    self.cancel_connect.store(true, Ordering::Release);
                    self.send(Command::Disconnect);
                    self.commands = None;
                    self.show_ended(&reason)?;
                }
            }
            CLOSE => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            FULLSCREEN => self.fullscreen()?,
            CAPTURE => {
                if self.capture.load(Ordering::Acquire) {
                    self.release();
                } else {
                    self.recapture()?;
                }
            }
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
            HOST_KEYS | HOST_SHORTCUTS | HOST_EXACT => {
                let host_id = self
                    .selected()
                    .and_then(|r| r.id.clone())
                    .context("Pair this host to save its key setting")?;
                let mut h = self
                    .saved
                    .iter()
                    .find(|h| h.id == host_id)
                    .cloned()
                    .context("saved host disappeared")?;
                h.key_mode =
                    if id == HOST_SHORTCUTS || (id == HOST_KEYS && h.key_mode == KeyMode::Exact) {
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
                if self.ime {
                    self.place_ime();
                }
            }
            RECREATE_DEVICE => self.send(Command::RecreateDevice),
            STATS => {
                self.show_stats = !self.show_stats;
                self.menu_checks();
                self.title();
            }
            302 | 303
                if notification == EN_SETFOCUS as usize
                    || notification == EN_KILLFOCUS as usize =>
            {
                if let Some(d) = &self.dialog {
                    unsafe {
                        let _ = InvalidateRect(Some(d.hwnd), None, false);
                    }
                }
            }
            302 if notification == EN_CHANGE as usize => {
                if let Some(d) = &self.dialog
                    && d.address.is_some()
                {
                    if !d.busy {
                        set_text(d.status, "");
                        unsafe {
                            let _ = PostMessageW(Some(d.hwnd), WM_APP + 20, WPARAM(0), LPARAM(0));
                        }
                    }
                    let raw = text(d.edit);
                    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
                    if digits.len() <= 12
                        && raw
                            .chars()
                            .all(|c| c.is_ascii_digit() || c.is_whitespace() || c == '-')
                    {
                        let grouped = digits
                            .as_bytes()
                            .chunks(3)
                            .map(|c| std::str::from_utf8(c).unwrap())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if grouped != raw {
                            set_text(d.edit, &grouped);
                            unsafe {
                                let edit = d.edit;
                                effects::defer(move || {
                                    smsg(
                                        edit,
                                        EM_SETSEL,
                                        WPARAM(grouped.len()),
                                        LPARAM(grouped.len() as isize),
                                    );
                                });
                            }
                        }
                    }
                }
            }
            303 if notification == EN_CHANGE as usize => {
                if let Some(d) = &self.dialog {
                    if !d.busy {
                        set_text(d.address_error, "");
                        unsafe {
                            let _ = PostMessageW(Some(d.hwnd), WM_APP + 20, WPARAM(0), LPARAM(0));
                        }
                    }
                    unsafe {
                        let _ = effects::enable(
                            d.connect,
                            !d.busy && d.address.is_none_or(|h| !text(h).trim().is_empty()),
                        );
                    }
                }
            }
            DIALOG_OK => self.dialog_ok()?,
            DIALOG_CANCEL => {
                self.request_options = None;
                self.close_dialog();
            }
            SOURCE => {
                self.options.source = Some("desktop".into());
                self.source = "Desktop".into();
                self.ime_at = None;
                self.send(Command::Source(StreamSource::Desktop {}));
                self.title();
            }
            id if id > SOURCE && id <= SOURCE + self.sources.len() => {
                let (id, title) = self.sources[id - SOURCE - 1].clone();
                self.options.source = Some(format!("window:{title}"));
                self.source = title;
                self.ime_at = None;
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
        unsafe {
            AppendMenuW(self.source_menu, MF_SEPARATOR, 0, None)?;
        }
        for (id, label) in [
            (FIT, "Fit"),
            (ONE, "1:1"),
            (STATS, "Show stats"),
            (SEND_KEYS, "Send keys…"),
            (CAD, "Ctrl+Alt+Del"),
            (CONNECT_WINDOW, "Connect to a Device…\tCtrl+K"),
        ] {
            append(self.source_menu, id, label)?;
        }
        self.menu_checks();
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
                        Ok(RefreshedHosts { saved, local, own }) => {
                            if !self.store_writing && !self.lookup.pending() {
                                self.store_busy(false);
                            }
                            self.refreshed(saved, local, own)?;
                        }
                        Err(e) => {
                            if !self.store_writing && !self.lookup.pending() {
                                self.store_busy(false);
                            }
                            set_text(self.status, &e);
                        }
                    }
                }
                UiEvent::Resolved(id, endpoint, result) if self.lookup.complete(id) => {
                    self.store_busy(self.store_writing);
                    if !self.closing && self.commands.is_none() && self.dialog.is_none() {
                        match result {
                            Ok(host) => self.start(host)?,
                            Err(_) => self.open_add(Some(endpoint))?,
                        }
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
                        Ok(ready) => {
                            let (h, link) = *ready;
                            self.close_dialog();
                            self.refresh()?;
                            self.start_live(h, Some(link))?;
                        }
                        Err(e) => {
                            if let Some(d) = &mut self.dialog {
                                d.busy = false;
                                set_text(d.connect, "Connect");
                                set_text(d.address_error, "");
                                set_text(d.status, "");
                                let needs_code =
                                    e.contains("pairing code") || e.contains("pairing secret");
                                set_text(
                                    if needs_code {
                                        d.status
                                    } else {
                                        d.address_error
                                    },
                                    &e,
                                );
                                if e.contains("pairing code the first time") {
                                    let address =
                                        d.address.map(text).unwrap_or_else(|| "device".into());
                                    let endpoint = Endpoint::parse(&address).ok();
                                    let name = self
                                        .saved
                                        .iter()
                                        .find(|h| {
                                            h.name.eq_ignore_ascii_case(&address)
                                                || endpoint
                                                    .as_ref()
                                                    .is_some_and(|e| h.endpoints().contains(e))
                                        })
                                        .map(|h| h.name.as_str())
                                        .unwrap_or(&address);
                                    set_text(d.hwnd, &format!("Pair with {name}"));
                                    set_text(d.title, &format!("Pair with {name}"));
                                    unsafe {
                                        let _ = effects::enable(d.edit, true);
                                        let _ = effects::focus(Some(d.edit));
                                    }
                                }
                                unsafe {
                                    let _ = effects::enable(d.connect, true);
                                    let _ = effects::enable(d.edit, true);
                                    if let Some(address) = d.address {
                                        let _ = effects::enable(address, true);
                                    }
                                }
                                unsafe {
                                    let _ = PostMessageW(
                                        Some(d.hwnd),
                                        WM_APP + 20,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            } else {
                                let hwnd = self.hwnd;
                                effects::defer(move || error(hwnd, &e));
                            }
                        }
                    }
                }
                UiEvent::Frame(g, size) if g == self.generation => {
                    if self.frame == [0, 0] {
                        self.toolbar_seen = Instant::now();
                        self.show_toolbar(true)?;
                    }
                    let resized = self.frame != size;
                    self.frame = size;
                    if resized && self.ime {
                        self.place_ime();
                    }
                    for h in self.children.iter().skip(7) {
                        unsafe {
                            let _ = effects::show(*h, SW_HIDE);
                        }
                    }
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
                UiEvent::Ended(g, reason, pairing_needed) if g == self.generation => {
                    self.release();
                    self.commands = None;

                    self.layout_toolbar(false)?;
                    self.frame = [0, 0];
                    self.close_dialog();
                    self.cursor = None;
                    self.cursor_shape = None;
                    self.cursor_rgba = None;
                    self.pending_catalog = None;
                    self.menu_exiting = false;
                    unsafe {
                        let _ = InvalidateRect(Some(self.hwnd), None, true);
                    }
                    self.show_ended(&if reason == "Disconnected" {
                        format!(
                            "Disconnected from {}.",
                            self.host
                                .as_ref()
                                .map(|h| h.name.as_str())
                                .unwrap_or("device")
                        )
                    } else {
                        reason.clone()
                    })?;
                    if pairing_needed {
                        let endpoint = self.host.as_ref().and_then(|h| {
                            h.last_worked
                                .clone()
                                .or_else(|| h.endpoints().into_iter().next())
                        });
                        self.open_add(endpoint)?;
                        if let Some(d) = &self.dialog {
                            set_text(
                                d.hwnd,
                                &format!(
                                    "Pair with {}",
                                    self.host
                                        .as_ref()
                                        .map(|h| h.name.as_str())
                                        .unwrap_or("device")
                                ),
                            );
                            set_text(d.title, &text(d.hwnd));
                            unsafe {
                                let _ =
                                    PostMessageW(Some(d.hwnd), WM_APP + 20, WPARAM(0), LPARAM(0));
                            }
                            set_text(
                                d.status,
                                "This device needs its pairing code the first time.",
                            );
                            unsafe {
                                let _ = effects::focus(Some(d.edit));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !self.is_stream
            && !self.closing
            && !self.store_busy
            && !self.lookup.pending()
            && self.dialog.is_none()
            && let Some(mut options) = self.requests.pop()
        {
            let host = options.host.take();
            self.request_options = Some(self.options.incoming(options));
            if let Some(host) = host {
                if let Err(e) = self.connect_requested(&host) {
                    self.request_options = None;
                    set_text(self.status, &format!("{e:#}"));
                }
            } else {
                self.request_options = None;
                self.refresh()?;
            }
        }
        Ok(())
    }
    fn show_ended(&mut self, reason: &str) -> Result<()> {
        while self.children.len() > 7 {
            if let Some(h) = self.children.pop() {
                unsafe {
                    let _ = effects::destroy(h);
                }
            }
        }
        for c in &self.children {
            unsafe {
                let _ = effects::show(*c, SW_HIDE);
            }
        }
        self.child(
            w!("STATIC"),
            "Connection ended",
            WINDOW_STYLE(SS_CENTER as u32),
            0,
        )?;
        self.child(w!("STATIC"), reason, WINDOW_STYLE(SS_CENTER as u32), 0)?;
        self.child(w!("BUTTON"), "Reconnect", WS_TABSTOP, RECONNECT)?;
        self.child(w!("BUTTON"), "Close", WS_TABSTOP, CLOSE)?;
        self.update_theme()?;
        self.layout_state()
    }
    fn layout_state(&self) -> Result<()> {
        if self.children.len() < 11 {
            return Ok(());
        }
        let mut r = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut r)?;
        }
        let d = |n| self.theme.d(n);
        let x = (r.right - d(420.)) / 2;
        let y = (r.bottom - d(180.)) / 2;
        unsafe {
            effects::move_window(self.children[7], x, y + d(60.), d(420.), d(28.), true)?;
            effects::move_window(self.children[8], x, y + d(98.), d(420.), d(48.), true)?;
            let ended = self.commands.is_none();
            let _ = effects::show(self.children[8], if ended { SW_SHOW } else { SW_HIDE });
            let _ = effects::show(self.children[10], if ended { SW_SHOW } else { SW_HIDE });
            effects::move_window(
                self.children[9],
                if ended {
                    r.right / 2 - d(106.)
                } else {
                    r.right / 2 - d(46.)
                },
                y + d(154.),
                d(if ended { 104. } else { 92. }),
                d(32.),
                true,
            )?;
            effects::move_window(
                self.children[10],
                r.right / 2 + d(10.),
                y + d(154.),
                d(92.),
                d(32.),
                true,
            )?;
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
        if self.toolbar_visible {
            let mut r = RECT::default();
            unsafe {
                GetWindowRect(self.toolbar_panel, &mut r)?;
            }
            let mut screen = point;
            unsafe {
                let _ = ClientToScreen(self.hwnd, &mut screen);
            }
            if screen.x >= r.left && screen.x < r.right && screen.y >= r.top && screen.y < r.bottom
            {
                if self.buttons == 0 {
                    return Ok(());
                }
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
        if msg == WM_LBUTTONDOWN {
            self.ime_at = Some(self.xy);
        }
        if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN) {
            unsafe {
                // An in-picture press belongs to this stream for the entire
                // drag. No DefWindowProc/menu activation may consume the click.
                let _ = effects::focus(Some(self.hwnd));
                effects::capture(self.hwnd);
            }
        }
        if up && self.buttons == 0 {
            unsafe {
                let _ = effects::release_capture(self.hwnd);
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
    fn paint(&self, dc: HDC) -> Result<()> {
        unsafe {
            let mut r = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut r);
            let t = &self.theme;
            let p = t.palette;
            let d = |n| t.d(n);
            ui::fill(dc, r, if self.is_stream { COLORREF(0) } else { p.bg });
            if !self.is_stream {
                t.text(
                    dc,
                    "Connect to a device",
                    ui::rect(d(28.), d(24.), r.right - d(240.), d(32.)),
                    22.,
                    700,
                    p.text,
                    DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                if self.rows.is_empty() {
                    let y = (r.bottom / 2 - d(54.)).max(d(108.));
                    t.icon(
                        dc,
                        "\u{e975}",
                        ui::rect(0, y, r.right, d(54.)),
                        44.,
                        p.accent,
                    );
                    t.text(
                        dc,
                        "No devices yet",
                        ui::rect(0, y + d(66.), r.right, d(26.)),
                        17.,
                        600,
                        p.text,
                        DT_CENTER | DT_SINGLELINE,
                    );
                    t.text(dc,"Devices running Sill on this network show up here. To reach one over Tailscale or the internet, add it by address.",ui::rect((r.right-d(380.))/2,y+d(102.),d(380.),d(54.)),13.,400,p.muted,DT_CENTER|DT_WORDBREAK);
                }
            } else if self.frame == [0, 0] {
                let y = (r.bottom - d(180.)) / 2;
                let icon = if self.commands.is_some() {
                    ui::glyph(crate::design::platform(
                        self.host.as_ref().and_then(|h| h.platform_hint()),
                        self.host.as_ref().map(|h| h.name.as_str()).unwrap_or(""),
                    ))
                } else {
                    "\u{f384}"
                };
                t.icon(dc, icon, ui::rect(0, y, r.right, d(48.)), 40., p.muted);
                if self.commands.is_some() {
                    ui::spinner(
                        dc,
                        ui::rect(r.right / 2 - d(8.), y + d(105.), d(16.), d(16.)),
                        p.muted,
                    );
                }
            }
        }
        Ok(())
    }
    fn draw_item(&self, draw: &DRAWITEMSTRUCT) {
        let t = &self.theme;
        let p = t.palette;
        let d = |n| t.d(n);
        let id = draw.CtlID as usize;
        let dc = draw.hDC;
        let r = draw.rcItem;
        if id >= TILE_BASE {
            ui::fill(dc, r, p.bg);
            let i = id - TILE_BASE;
            let Some(row) = self.rows.get(i) else {
                return;
            };
            let amount = self.hover.get(i).copied().unwrap_or(0.);
            let focus = draw.itemState.0 & ODS_FOCUS.0 != 0;
            let amount = if focus { 1. } else { amount };
            ui::rounded(
                dc,
                r,
                d(12.),
                d(1.),
                ui::mix(p.card, p.accent, 0.12 * amount),
                ui::mix(p.stroke, p.accent, 0.55 * amount),
            );
            unsafe {
                let saved = SaveDC(dc);
                let clip = CreateRoundRectRgn(
                    r.left + 1,
                    r.top + 1,
                    r.right - 1,
                    r.bottom - 1,
                    d(24.),
                    d(24.),
                );
                SelectClipRgn(dc, Some(clip));
                ui::fill(
                    dc,
                    ui::rect(r.left + 1, r.top + 1, r.right - r.left - 2, d(96.) - 1),
                    ui::mix(p.band, p.accent, 0.12 * amount),
                );
                let _ = RestoreDC(dc, saved);
                let _ = DeleteObject(clip.into());
            }
            let host = self.saved.iter().find(|h| Some(&h.id) == row.id.as_ref());
            t.icon(
                dc,
                ui::glyph(crate::design::platform(
                    host.and_then(|h| h.platform_hint()),
                    &row.name,
                )),
                ui::rect(r.left, r.top, r.right - r.left, d(96.)),
                30.,
                ui::mix(p.card, p.text, 0.85),
            );
            t.text(
                dc,
                &row.name,
                ui::rect(
                    r.left + d(12.),
                    r.top + d(108.),
                    r.right - r.left - d(24.),
                    d(20.),
                ),
                14.,
                500,
                p.text,
                DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            let state = crate::design::state_line(
                row.nearby,
                host.and_then(|h| h.last_connected),
                sill_core::wire::now(),
            );
            let x = if row.nearby {
                t.text(
                    dc,
                    "●",
                    ui::rect(r.left + d(12.), r.top + d(134.), d(10.), d(14.)),
                    7.,
                    400,
                    ui::rgb(0x64cd89),
                    DT_SINGLELINE | DT_VCENTER,
                );
                d(22.)
            } else {
                d(12.)
            };
            t.text(
                dc,
                if row.nearby { "Nearby" } else { &state },
                ui::rect(
                    r.left + x,
                    r.top + d(132.),
                    r.right - r.left - x - d(12.),
                    d(18.),
                ),
                12.,
                400,
                p.muted,
                DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            return;
        }
        if self.toolbar.contains(&draw.hwndItem) {
            let bg = ui::rgb(0x292c32);
            ui::fill(dc, r, bg);
            let selected = match id {
                MAC => self
                    .host
                    .as_ref()
                    .is_some_and(|h| h.key_mode == KeyMode::MacShortcuts),
                EXACT => self
                    .host
                    .as_ref()
                    .is_some_and(|h| h.key_mode == KeyMode::Exact),
                CAPTURE => self.capture.load(Ordering::Acquire),
                _ => false,
            };
            if id == MAC || id == EXACT || selected {
                ui::rounded(
                    dc,
                    r,
                    d(5.),
                    d(1.),
                    if selected {
                        ui::mix(bg, p.accent, 0.35)
                    } else {
                        ui::rgb(0x3e4148)
                    },
                    bg,
                );
            }
            match id {
                CAPTURE => t.icon(
                    dc,
                    "\u{e765}",
                    r,
                    14.,
                    if selected { p.accent } else { p.text },
                ),
                FULLSCREEN => t.icon(dc, "\u{e740}", r, 14., p.text),
                DISCONNECT => t.icon(dc, "\u{e711}", r, 14., p.text),
                0 => {
                    use crate::design::RttColor::*;
                    let color = match crate::design::rtt_color(self.stats["rtt_ms"].as_f64()) {
                        Unknown => p.muted,
                        Green => ui::rgb(0x64cd89),
                        Amber => ui::rgb(0xe6b95c),
                        Red => ui::rgb(0xf07178),
                    };
                    t.text(
                        dc,
                        "●",
                        ui::rect(0, 0, d(14.), r.bottom),
                        9.,
                        400,
                        color,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                    let label = self.stats["rtt_ms"]
                        .as_f64()
                        .filter(|ms| *ms >= 0.)
                        .map(|ms| format!("{ms:.0} ms"))
                        .unwrap_or_else(|| "— ms".into());
                    t.text(
                        dc,
                        &label,
                        ui::rect(d(16.), 0, r.right - d(16.), r.bottom),
                        12.,
                        400,
                        p.text,
                        DT_VCENTER | DT_SINGLELINE,
                    );
                }
                _ => t.text(
                    dc,
                    &text(draw.hwndItem),
                    r,
                    13.,
                    400,
                    if id == SOURCE_PICKER {
                        p.accent
                    } else {
                        p.text
                    },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                ),
            }
        } else {
            ui::fill(dc, r, if self.is_stream { COLORREF(0) } else { p.bg });
            ui::button(
                t,
                draw,
                &text(draw.hwndItem),
                id == RECONNECT || draw.hwndItem == self.empty,
                false,
                None,
            );
        }
    }
    fn update_theme(&mut self) -> Result<()> {
        let dark = self.is_stream || ui::system_dark();
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
        let old = std::mem::replace(&mut self.theme, ui::Theme::new(dark, dpi));
        for (i, h) in self.children.iter().enumerate() {
            unsafe {
                smsg(
                    *h,
                    WM_SETFONT,
                    WPARAM(if self.is_stream && i == 7 {
                        self.theme.heading.0 as usize
                    } else {
                        self.theme.body.0 as usize
                    }),
                    LPARAM(1),
                );
            }
        }
        if !self.empty.is_invalid() {
            unsafe {
                smsg(
                    self.empty,
                    WM_SETFONT,
                    WPARAM(self.theme.body.0 as usize),
                    LPARAM(0),
                );
            }
        }
        for h in [self.grid, self.toolbar_panel] {
            if !h.is_invalid() {
                unsafe {
                    let _ = PostMessageW(Some(h), WM_SETTINGCHANGE, WPARAM(0), LPARAM(0));
                }
            }
        }
        if let Some(dialog) = &self.dialog {
            unsafe {
                let _ = PostMessageW(Some(dialog.hwnd), WM_SETTINGCHANGE, WPARAM(0), LPARAM(0));
            }
        }
        effects::defer(move || drop(old));
        ui::chrome(self.hwnd, dark);
        self.layout()
    }
    fn select_tile(&mut self, index: usize, focus: bool) -> Result<()> {
        if index >= self.rows.len() {
            return Ok(());
        }
        unsafe {
            smsg(self.list, LB_SETCURSEL, WPARAM(index), LPARAM(0));
        }
        let mut r = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut r)?;
        }
        let tile = crate::design::tile_rect(index, r.right, self.theme.dpi, self.scroll);
        if tile.y < self.theme.d(100.) {
            self.scroll -= (self.theme.d(100.) - tile.y).max(0);
        } else if tile.y + tile.height > r.bottom - self.theme.d(12.) {
            self.scroll += tile.y + tile.height - r.bottom + self.theme.d(12.);
        }
        self.layout()?;
        if focus {
            unsafe {
                let _ = effects::focus(Some(self.tiles[index]));
            }
        }
        Ok(())
    }
    fn dispatch(&mut self, msg: u32, w: WPARAM, l: LPARAM) -> Result<Option<LRESULT>> {
        match msg {
            WM_DRAWITEM => {
                self.draw_item(unsafe { &*(l.0 as *const DRAWITEMSTRUCT) });
                return Ok(Some(LRESULT(1)));
            }
            WM_CONTEXTMENU if !self.is_stream => {
                let target = HWND(w.0 as *mut _);
                let Some(index) = self.tiles.iter().position(|h| *h == target) else {
                    return Ok(Some(LRESULT(0)));
                };
                self.select_tile(index, false)?;
                if self.selected().is_none() {
                    return Ok(Some(LRESULT(0)));
                }
                let mut point = POINT {
                    x: l.0 as i16 as i32,
                    y: (l.0 >> 16) as i16 as i32,
                };
                unsafe {
                    if crate::design::keyboard_context(point.x, point.y) {
                        let mut r = RECT::default();
                        GetWindowRect(target, &mut r)?;
                        point = POINT {
                            x: r.left,
                            y: r.bottom,
                        };
                    }
                    let cleanup = PopupMenu(CreatePopupMenu()?);
                    let menu = cleanup.0;
                    append(menu, CONNECT, "Connect")?;
                    if let Some(host) = self
                        .selected()
                        .and_then(|r| self.saved.iter().find(|h| Some(&h.id) == r.id.as_ref()))
                    {
                        append(menu, REMOVE, "Forget")?;
                        append(menu, HOST_SHORTCUTS, "Shortcuts")?;
                        append(menu, HOST_EXACT, "Exact")?;
                        let _ = CheckMenuRadioItem(
                            menu,
                            HOST_SHORTCUTS as u32,
                            HOST_EXACT as u32,
                            if host.key_mode == KeyMode::Exact {
                                HOST_EXACT
                            } else {
                                HOST_SHORTCUTS
                            } as u32,
                            MF_BYCOMMAND.0,
                        );
                    }
                    self.release();
                    self.menu_open = true;
                    let hwnd = self.hwnd;
                    effects::defer(move || {
                        popup(hwnd, cleanup.0, Some(point));
                        drop(cleanup);
                    });
                }
            }
            WM_MOUSEWHEEL if !self.is_stream => {
                self.scroll -= (w.0 >> 16) as i16 as i32 * self.theme.d(48.) / 120;
                self.layout()?;
            }
            WM_VSCROLL if !self.is_stream => {
                let mut info = SCROLLINFO {
                    cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                    fMask: SIF_ALL,
                    ..Default::default()
                };
                unsafe {
                    let _ = GetScrollInfo(self.hwnd, SB_VERT, &mut info);
                }
                match w.0 as u16 as u32 {
                    0 => self.scroll -= self.theme.d(32.),
                    1 => self.scroll += self.theme.d(32.),
                    2 => self.scroll -= info.nPage as i32,
                    3 => self.scroll += info.nPage as i32,
                    4 | 5 => self.scroll = info.nTrackPos,
                    _ => {}
                }
                self.layout()?;
            }
            WM_SETTINGCHANGE => self.update_theme()?,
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
            CAPTURE_READY => self.capture_ready()?,
            MENU_DONE => {
                self.menu_open = false;
                self.menu_exiting = true;
                if w.0 != 0 && !self.closing {
                    self.command(w.0, 0)?;
                }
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
                            effects::destroy(self.hwnd)?;
                        }
                    }
                    return Ok(Some(LRESULT(0)));
                }
                self.drain()?;
                let mut point = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut point);
                    let _ = ScreenToClient(self.hwnd, &mut point);
                }
                if self.is_stream {
                    let top = self.buttons == 0
                        && unsafe { GetForegroundWindow() } == self.hwnd
                        && point.y >= 0
                        && point.y < self.theme.d(100.)
                        && point.x >= 0
                        && point.x < self.settings.lock().map(|s| s.size[0]).unwrap_or(0) as i32;
                    if top || self.menu_open {
                        self.toolbar_seen = Instant::now();
                    }
                    self.show_toolbar(crate::design::toolbar_visible(
                        self.commands.is_some() && self.frame != [0, 0],
                        ui::animations(),
                        top,
                        self.menu_open,
                        self.toolbar_seen.elapsed().as_millis(),
                    ))?;
                    if self.commands.is_some() && self.frame == [0, 0] {
                        unsafe {
                            let _ = InvalidateRect(Some(self.hwnd), None, false);
                        }
                    }
                } else {
                    let mut r = RECT::default();
                    unsafe {
                        GetClientRect(self.hwnd, &mut r)?;
                    }
                    for (i, h) in self.tiles.iter().enumerate() {
                        let tile =
                            crate::design::tile_rect(i, r.right, self.theme.dpi, self.scroll);
                        let hot = point.x >= tile.x
                            && point.x < tile.x + tile.width
                            && point.y >= tile.y.max(self.theme.d(100.))
                            && point.y < tile.y + tile.height;
                        let goal = if hot { 1. } else { 0. };
                        let old = self.hover[i];
                        self.hover[i] = if ui::animations() {
                            old + (goal - old) * 0.4
                        } else {
                            goal
                        };
                        if (self.hover[i] - goal).abs() < 0.01 {
                            self.hover[i] = goal;
                        }
                        if old != self.hover[i] {
                            unsafe {
                                let _ = InvalidateRect(Some(*h), None, false);
                            }
                        }
                    }
                }
                if let Some(dialog) = &self.dialog
                    && dialog.busy
                {
                    unsafe {
                        let _ = InvalidateRect(Some(dialog.connect), None, false);
                    }
                }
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
            WM_SIZE => {
                self.layout()?;
                self.layout_state()?;
                if self.ime {
                    self.place_ime();
                }
            }
            WM_GETMINMAXINFO => {
                let info = unsafe { &mut *(l.0 as *mut MINMAXINFO) };
                let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as i32;
                info.ptMinTrackSize = POINT {
                    x: (if self.is_stream { 700 } else { 520 }) * dpi / 96,
                    y: (if self.is_stream { 420 } else { 380 }) * dpi / 96,
                };
            }
            WM_DPICHANGED => {
                let r = unsafe { &*(l.0 as *const RECT) };
                unsafe {
                    effects::position(
                        self.hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
                self.update_theme()?;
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
                self.place_ime();
                return Ok(None);
            }
            WM_IME_NOTIFY if w.0 as u32 == IMN_OPENCANDIDATE && self.is_stream => {
                self.place_ime();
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
            WM_CTLCOLORSTATIC => {
                let p = self.theme.palette;
                let dc = HDC(w.0 as *mut _);
                unsafe {
                    SetTextColor(
                        dc,
                        if self.is_stream
                            && self.children.get(7).is_some_and(|h| h.0 as isize == l.0)
                        {
                            p.text
                        } else {
                            p.muted
                        },
                    );
                    SetBkColor(dc, if self.is_stream { COLORREF(0) } else { p.bg });
                    return Ok(Some(LRESULT(if self.is_stream {
                        GetStockObject(BLACK_BRUSH).0 as isize
                    } else {
                        self.theme.brush.0 as isize
                    })));
                }
            }
            WM_PAINT => {
                if self.is_stream && self.frame != [0, 0] && self.commands.is_some() {
                    unsafe {
                        let _ = ValidateRect(Some(self.hwnd), None);
                    }
                    if let Ok(mut s) = self.settings.lock() {
                        s.repaint = true;
                    }
                    self.send(Command::Redraw);
                } else {
                    self.paint(HDC(w.0 as *mut _))?;
                }
            }
            WM_ERASEBKGND => return Ok(Some(LRESULT(1))),
            WM_CLOSE => {
                if self.menu_open {
                    unsafe {
                        let _ = EndMenu();
                    }
                }
                self.requests.close();
                self.save_frame();
                self.closing = true;
                self.cancel_connect.store(true, Ordering::Release);
                self.release();
                self.send(Command::Disconnect);
                self.stop.store(true, Ordering::Release);
                // Keep HWND alive until the presentation worker has exited. WM_TIMER
                // polls completion without joining a running thread on the UI thread.
                if self.worker.is_none() {
                    unsafe {
                        effects::destroy(self.hwnd)?;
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
impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            if !self.menu_bar.is_invalid() {
                let _ = DestroyMenu(self.menu_bar);
            }
        }
    }
}
fn mode_name(mode: KeyMode) -> &'static str {
    match mode {
        KeyMode::MacShortcuts => "Shortcuts",
        KeyMode::Exact => "Exact",
    }
}
fn append(menu: HMENU, id: usize, label: &str) -> Result<()> {
    unsafe {
        AppendMenuW(menu, MF_STRING, id, PCWSTR(wide(label).as_ptr()))?;
    }
    Ok(())
}
struct PopupMenu(HMENU);
impl Drop for PopupMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}
fn popup(hwnd: HWND, menu: HMENU, point: Option<POINT>) {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let point = point.unwrap_or_else(|| {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            p
        });
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY,
            point.x,
            point.y,
            Some(0),
            hwnd,
            None,
        )
        .0 as usize;
        let _ = PostMessageW(Some(hwnd), MENU_DONE, WPARAM(command), LPARAM(0));
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }
}
struct WindowState {
    app: Box<RefCell<App>>,
    inbox: Arc<crate::instance::Inbox<Options>>,
    connect: bool,
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(l.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        // DefWindowProc stores the window title; returning early left Connect untitled.
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowState;
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
    }
    if !ptr.is_null() {
        let state = unsafe { &*ptr };
        if msg == WM_COPYDATA {
            if !state.connect || l.0 == 0 {
                return LRESULT(0);
            }
            let data = unsafe { &*(l.0 as *const COPYDATASTRUCT) };
            if data.dwData != 1 || data.cbData > 65536 || data.lpData.is_null() {
                return LRESULT(0);
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize)
            };
            return LRESULT(
                serde_json::from_slice(bytes)
                    .ok()
                    .is_some_and(|options| state.inbox.accept(options)) as isize,
            );
        }
        if msg == WM_DESTROY {
            unsafe {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        // BeginPaint can synchronously send WM_ERASEBKGND; EndPaint also runs after dispatch's borrow.
        let paint = (msg == WM_PAINT).then(|| ui::Paint::begin(hwnd));
        let w = paint.as_ref().map_or(w, |p| WPARAM(p.dc.0 as usize));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Win32 can synchronously reenter during layout/focus changes; never alias &mut App.
            if let Ok(mut app) = state.app.try_borrow_mut() {
                app.hwnd = hwnd;
                app.dispatch(msg, w, l)
            } else if msg == WM_CLOSE {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, w, l);
                }
                Ok(Some(LRESULT(0)))
            } else if msg == WM_COMMAND {
                // Native controls notify synchronously, including from focus/layout.
                // Preserve the notification until App's current borrow has ended.
                unsafe {
                    if let Err(e) = PostMessageW(Some(hwnd), msg, w, l) {
                        tracing::error!("could not defer control notification: {e}");
                    }
                }
                Ok(Some(LRESULT(0)))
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
        drop(paint);
        if state.app.try_borrow_mut().is_ok() {
            effects::flush();
        }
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
struct WindowLifetime<'a> {
    hwnd: HWND,
    app: &'a RefCell<App>,
}
impl Drop for WindowLifetime<'_> {
    fn drop(&mut self) {
        let worker = {
            let mut a = self.app.borrow_mut();
            a.requests.close();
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
        effects::flush();
    }
}
pub fn run(options: Options) -> Result<()> {
    let mut instance = None;
    for _ in 0..100 {
        match crate::instance::acquire()? {
            crate::instance::Acquisition::Open(guard) => {
                instance = Some(guard);
                break;
            }
            crate::instance::Acquisition::Existing(hwnd) => {
                let bytes = serde_json::to_vec(&options)?;
                let data = COPYDATASTRUCT {
                    dwData: 1,
                    cbData: bytes.len() as u32,
                    lpData: bytes.as_ptr() as *mut _,
                };
                let mut delivered = 0;
                let sent = unsafe {
                    SendMessageTimeoutW(
                        hwnd,
                        WM_COPYDATA,
                        WPARAM(0),
                        LPARAM((&data as *const COPYDATASTRUCT) as isize),
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        500,
                        Some(&mut delivered),
                    )
                };
                if sent.0 != 0 && delivered == 1 {
                    crate::instance::focus_window(hwnd);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let instance = instance.context("Connect is not responding. Close Connect and try again.")?;
    register_classes()?;
    let streams = Arc::new(Mutex::new(Vec::new()));
    run_window(options, None, streams.clone())?;
    drop(instance); // a closed Connect can be reopened while its streams finish
    let workers = std::mem::take(&mut *streams.lock().unwrap());
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}
fn run_window(
    options: Options,
    initial: Option<(SavedHost, Option<LiveLink>)>,
    streams: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let directory = identity::default_directory()?;
    let (tx, rx) = mpsc::channel();
    let inbox = Arc::new(crate::instance::Inbox::default());
    let app = Box::new(RefCell::new(App {
        hwnd: HWND::default(),
        is_stream: initial.is_some(),
        streams,
        requests: inbox.clone(),
        request_options: None,
        toolbar: vec![],
        toolbar_panel: HWND::default(),
        tooltip: HWND::default(),
        tooltip_names: vec![],
        theme: ui::Theme::new(
            initial.is_some() || ui::system_dark(),
            unsafe { GetDpiForSystem() }.max(96),
        ),
        grid: HWND::default(),
        tiles: vec![],
        hover: vec![],
        scroll: 0,
        empty: HWND::default(),
        toolbar_seen: Instant::now(),
        toolbar_visible: false,
        fullscreen_restore: None,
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
        lookup: crate::address::Lookup::default(),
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
        menu_bar: HMENU::default(),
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
        ime_at: None,
        unicode_packet: false,
        closing: false,
        cancel_connect: Arc::new(AtomicBool::new(false)),
    }));
    let state = Box::new(WindowState {
        app,
        inbox,
        connect: initial.is_none(),
    });
    let app = &state.app;
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            if initial.is_some() {
                w!("SillViewer")
            } else {
                w!("SillConnect")
            },
            w!("Connect"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            (if initial.is_some() { 1100 } else { 640 }) * GetDpiForSystem() as i32 / 96,
            (if initial.is_some() { 720 } else { 460 }) * GetDpiForSystem() as i32 / 96,
            None,
            None,
            Some(instance.into()),
            Some((&*state as *const WindowState).cast()),
        )?;
        let _lifetime = WindowLifetime { hwnd, app };
        {
            let mut a = app.borrow_mut();
            a.hwnd = hwnd;
            a.notify.hwnd = hwnd.0 as usize;
            a.theme = ui::Theme::new(
                a.is_stream || ui::system_dark(),
                GetDpiForWindow(hwnd).max(96),
            );
            ui::chrome(hwnd, a.is_stream || ui::system_dark());
            a.init()?;
            if let Some((host, live)) = initial {
                a.host = Some(host.clone());
                a.restore_frame();
                drop(a);
                effects::flush();
                app.borrow_mut().update_theme()?;
                app.borrow_mut().start_live(host, live)?;
            } else {
                a.restore_frame();
                drop(a);
                effects::flush();
                app.borrow_mut().update_theme()?;
            }
        }
        effects::flush();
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
            if dialog.is_some() && msg.message == WM_KEYDOWN && matches!(msg.wParam.0, 13 | 27) {
                invoke(
                    app,
                    if msg.wParam.0 == 13 {
                        DIALOG_OK
                    } else {
                        DIALOG_CANCEL
                    },
                );
                continue;
            }
            if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
                let a = app.borrow();
                let shortcut = crate::design::local_shortcut(
                    a.capture.load(Ordering::Acquire),
                    a.is_stream,
                    msg.wParam.0 as u16,
                    GetKeyState(VK_CONTROL.0 as i32) < 0,
                    GetKeyState(VK_MENU.0 as i32) < 0,
                );
                drop(a);
                if let Some(shortcut) = shortcut {
                    // Repeated keydown must not open duplicate dialogs/windows or close twice.
                    if msg.lParam.0 & (1 << 30) == 0 {
                        match shortcut {
                            crate::design::LocalShortcut::Connect => invoke(app, CONNECT_WINDOW),
                            crate::design::LocalShortcut::Add => invoke(app, MANUAL),
                            crate::design::LocalShortcut::Close => {
                                if dialog.is_some() {
                                    invoke(app, DIALOG_CANCEL);
                                } else {
                                    let _ =
                                        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            if dialog.is_some_and(|d| IsDialogMessageW(d, &msg).as_bool()) {
                continue;
            }
            if !app.borrow().is_stream && dialog.is_none() && msg.message == WM_KEYDOWN {
                let mut a = app.borrow_mut();
                let current = a.tiles.iter().position(|h| *h == msg.hwnd);
                if msg.wParam.0 == VK_TAB.0 as usize {
                    let mut order = vec![a.manual];
                    if a.rows.is_empty() {
                        order.push(a.empty);
                    } else {
                        order.extend(a.tiles.iter().copied());
                    }
                    let index = order
                        .iter()
                        .position(|h| *h == msg.hwnd)
                        .unwrap_or(order.len() - 1);
                    let next = if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                        (index + order.len() - 1) % order.len()
                    } else {
                        (index + 1) % order.len()
                    };
                    let target = order[next];
                    let result = if let Some(tile) = a.tiles.iter().position(|h| *h == target) {
                        a.select_tile(tile, true)
                    } else {
                        let _ = effects::focus(Some(target));
                        Ok(())
                    };
                    drop(a);
                    effects::flush();
                    if let Err(e) = result {
                        error(hwnd, &format!("{e:#}"));
                    }
                    continue;
                }
                if let Some(index) = current {
                    let width = a.settings.lock().map(|s| s.size[0]).unwrap_or(640);
                    let columns =
                        crate::design::grid_columns(width as f64 * 96. / a.theme.dpi as f64);
                    let next = match msg.wParam.0 as u16 {
                        0x25 => Some(index.saturating_sub(1)),
                        0x27 => Some((index + 1).min(a.tiles.len() - 1)),
                        0x26 => Some(index.saturating_sub(columns)),
                        0x28 => Some((index + columns).min(a.tiles.len() - 1)),
                        0x24 => Some(0),
                        0x23 => Some(a.tiles.len() - 1),
                        _ => None,
                    };
                    if let Some(next) = next {
                        let result = a.select_tile(next, true);
                        drop(a);
                        effects::flush();
                        if let Err(e) = result {
                            error(hwnd, &format!("{e:#}"));
                        }
                        continue;
                    }
                    if msg.wParam.0 == VK_RETURN.0 as usize {
                        drop(a);
                        if msg.lParam.0 & (1 << 30) != 0 {
                            continue;
                        }
                        invoke(app, TILE_BASE + index);
                        continue;
                    }
                }
            }
            if dialog.is_none()
                && msg.message == WM_KEYDOWN
                && !app.borrow().capture.load(Ordering::Acquire)
            {
                if msg.wParam.0 == VK_RETURN.0 as usize {
                    let id = GetDlgCtrlID(msg.hwnd) as usize;
                    if matches!(id, MANUAL | RECONNECT | CLOSE) {
                        invoke(app, id);
                        continue;
                    }
                }
                if app.borrow().is_stream
                    && msg.wParam.0 == VK_TAB.0 as usize
                    && IsDialogMessageW(hwnd, &msg).as_bool()
                {
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    app.borrow().stop.store(true, Ordering::Release);
    Ok(())
}

fn register_classes() -> Result<()> {
    unsafe {
        ensure!(
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_STANDARD_CLASSES,
            })
            .as_bool(),
            "initialize common controls"
        );
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            hInstance: instance.into(),
            lpszClassName: w!("SillViewer"),
            lpfnWndProc: Some(wndproc),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "register viewer window");
        let dialog = WNDCLASSW {
            lpszClassName: w!("SillViewerDialog"),
            lpfnWndProc: Some(ui::surface_proc),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..class
        };
        ensure!(RegisterClassW(&dialog) != 0, "register pairing dialog");

        let surface = WNDCLASSW {
            lpszClassName: w!("SillSurface"),
            lpfnWndProc: Some(ui::surface_proc),
            ..class
        };
        ensure!(RegisterClassW(&surface) != 0, "register viewer surface");
        let connect = WNDCLASSW {
            lpszClassName: w!("SillConnect"),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..class
        };
        ensure!(RegisterClassW(&connect) != 0, "register Connect window");
    }
    Ok(())
}

fn network_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("viewer network runtime")
    })
}

fn invoke(app: &RefCell<App>, command: usize) {
    let result = app.borrow_mut().command(command, 0);
    effects::flush();
    if let Err(e) = result {
        let hwnd = app.borrow().hwnd;
        error(hwnd, &format!("{e:#}"));
    }
}
