use crate::{
    session::Host,
    stage2::{CONTROL_CAP, Clipboard, ClipboardEcho, ClipboardSubscription},
    wire::{Message, kind},
};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{DataExchange::*, Memory::*},
        UI::WindowsAndMessaging::*,
    },
    core::w,
};
pub struct Request {
    pub arrived: crate::lock_policy::Snapshot,
    pub session: usize,
    pub clip: Option<Clipboard>,
    pub output: tokio::sync::mpsc::Sender<Message>,
    pub done: tokio::sync::oneshot::Sender<()>,
}
struct Subscriber {
    policy: ClipboardSubscription,
    output: tokio::sync::mpsc::Sender<Message>,
}
struct Board;
impl Drop for Board {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
fn open(hwnd: HWND) -> Result<Board> {
    unsafe {
        OpenClipboard(Some(hwnd))?;
    }
    Ok(Board)
}
unsafe fn get_bytes(format: u32) -> Result<Vec<u8>> {
    unsafe {
        let h = GetClipboardData(format)?;
        let h = HGLOBAL(h.0);
        let n = GlobalSize(h);
        ensure!(n <= 32 * 1024 * 1024 && n > 0, "clipboard allocation size");
        let ptr = GlobalLock(h);
        ensure!(!ptr.is_null(), "clipboard lock");
        let bytes = std::slice::from_raw_parts(ptr as *const u8, n).to_vec();
        let _ = GlobalUnlock(h);
        Ok(bytes)
    }
}
enum ReadError {
    Locked,
    Rejected(anyhow::Error),
}
fn marker() -> &'static [u8; 16] {
    static MARKER: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    MARKER.get_or_init(rand::random)
}
fn read(hwnd: HWND, images: bool, host: &Host) -> std::result::Result<Clipboard, ReadError> {
    if host.lock_snapshot().reading.protected() {
        return Err(ReadError::Locked);
    }
    let _board = open(hwnd).map_err(|_| ReadError::Locked)?;
    if host.lock_snapshot().reading.protected() {
        return Err(ReadError::Locked);
    }
    read_open(images).map_err(ReadError::Rejected)
}
fn read_open(images: bool) -> Result<Clipboard> {
    unsafe {
        let own = RegisterClipboardFormatW(w!("SillClipboardOrigin"));
        if IsClipboardFormatAvailable(own).is_ok()
            && get_bytes(own).is_ok_and(|b| b.get(..16) == Some(marker().as_slice()))
        {
            return Ok(Clipboard::default());
        }
        if IsClipboardFormatAvailable(13).is_ok() {
            let bytes = get_bytes(13)?;
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .take_while(|u| *u != 0)
                .collect();
            let text = String::from_utf16(&units)?;
            let clip = Clipboard {
                text: Some(text),
                ..Default::default()
            };
            clip.validate()?;
            if clip.has_content() {
                return Ok(clip);
            }
        }
        if images {
            let png_format = RegisterClipboardFormatW(w!("PNG"));
            if IsClipboardFormatAvailable(png_format).is_ok() {
                let bytes = get_bytes(png_format)?;
                ensure!(
                    bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "clipboard PNG header"
                );
                let clip = Clipboard {
                    image: Some(STANDARD.encode(bytes)),
                    ..Default::default()
                };
                clip.validate()?;
                return Ok(clip);
            }
            // CF_DIB is a packed BITMAPINFO, without the 14-byte BMP file header.
            if IsClipboardFormatAvailable(8).is_ok() {
                let dib = get_bytes(8)?;
                let png = dib_png(&dib)?;
                let clip = Clipboard {
                    image: Some(STANDARD.encode(png)),
                    ..Default::default()
                };
                clip.validate()?;
                return Ok(clip);
            }
        }
    }
    Ok(Clipboard::default())
}
fn dib_png(dib: &[u8]) -> Result<Vec<u8>> {
    use image::ImageDecoder;
    ensure!(dib.len() >= 40, "short clipboard DIB");
    let header = u32::from_le_bytes(dib[0..4].try_into()?) as usize;
    let bits = u16::from_le_bytes(dib[14..16].try_into()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into()?);
    let used = u32::from_le_bytes(dib[32..36].try_into()?) as usize;
    let colors = if used > 0 {
        used
    } else if bits <= 8 {
        1usize << bits
    } else {
        0
    };
    let offset = 14usize
        .checked_add(header)
        .and_then(|n| n.checked_add(colors.checked_mul(4)?))
        .and_then(|n| {
            n.checked_add(if header == 40 && compression == 3 {
                12
            } else {
                0
            })
        })
        .ok_or_else(|| anyhow::anyhow!("DIB size overflow"))?;
    ensure!(header >= 40 && offset <= dib.len() + 14, "bad DIB offset");
    let mut bmp = b"BM".to_vec();
    bmp.extend(((dib.len() + 14) as u32).to_le_bytes());
    bmp.extend([0u8; 4]);
    bmp.extend((offset as u32).to_le_bytes());
    bmp.extend(dib);
    let mut decoder = image::codecs::bmp::BmpDecoder::new(std::io::Cursor::new(&bmp))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    decoder.set_limits(limits)?;
    let image = image::DynamicImage::from_decoder(decoder)?;
    let mut png = std::io::Cursor::new(vec![]);
    image.write_to(&mut png, image::ImageFormat::Png)?;
    Ok(png.into_inner())
}
unsafe fn put_bytes(format: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            anyhow::bail!("clipboard write lock");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(h);
        if let Err(e) = SetClipboardData(format, Some(HANDLE(h.0))) {
            let _ = GlobalFree(Some(h));
            return Err(e.into());
        }
    }
    Ok(())
}
fn write(
    hwnd: HWND,
    clip: &Clipboard,
    host: &Host,
    arrived: crate::lock_policy::Snapshot,
) -> Result<u32> {
    clip.validate()?;
    let text = clip.text.as_ref().filter(|s| !s.is_empty()).map(|s| {
        s.encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    });
    let png = clip
        .image
        .as_ref()
        .map(|s| STANDARD.decode(s))
        .transpose()?;
    if let Some(png) = &png {
        ensure!(
            png.starts_with(b"\x89PNG\r\n\x1a\n"),
            "clipboard image must be PNG"
        );
    }
    let dib = png
        .as_ref()
        .map(|bytes| -> Result<Vec<u8>> {
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(bytes),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(128 * 1024 * 1024);
            reader.limits(limits);
            let image = reader.decode()?;
            let mut bmp = std::io::Cursor::new(vec![]);
            image.write_to(&mut bmp, image::ImageFormat::Bmp)?;
            let bytes = bmp.into_inner();
            ensure!(bytes.len() > 14, "PNG conversion produced no DIB");
            Ok(bytes[14..].to_vec())
        })
        .transpose()?;
    let _board = open(hwnd)?;
    ensure!(
        host.lock_snapshot() == arrived && !arrived.reading.protected(),
        "The PC is locked."
    );
    unsafe {
        EmptyClipboard()?;
        if let Some(bytes) = text {
            put_bytes(13, &bytes)?;
        }
        if let Some(bytes) = png {
            put_bytes(RegisterClipboardFormatW(w!("PNG")), &bytes)?;
        }
        if let Some(bytes) = dib {
            put_bytes(8, &bytes)?;
        }
        put_bytes(
            RegisterClipboardFormatW(w!("SillClipboardOrigin")),
            marker(),
        )?;
        drop(_board);
        Ok(GetClipboardSequenceNumber())
    }
}
unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}
pub fn start(host: Arc<Host>) -> (SyncSender<Request>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::sync_channel::<Request>(16);
    let worker = std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let hwnd = crate::platform_window::message_window("SillClipboard", Some(wndproc))?;
            unsafe {
                AddClipboardFormatListener(hwnd)?;
            }
            let mut subscribers = HashMap::<usize, Subscriber>::new();
            let mut echo = ClipboardEcho::default();
            let mut sequence = unsafe { GetClipboardSequenceNumber() };
            let mut changed = false;
            let mut retry = Instant::now();
            let mut progress = crate::stage2::ClipboardReadProgress::default();
            let mut attempted_sequence = sequence;
            while !host.shutdown.load(Ordering::Acquire) {
                while let Ok(request) = rx.try_recv() {
                    if !host
                        .input_counts
                        .lock()
                        .unwrap()
                        .contains_key(&request.session)
                    {
                        subscribers.remove(&request.session);
                        let _ = request.done.send(());
                        continue;
                    }
                    if let Some(clip) = request.clip {
                        if clip.has_content()
                            && (host.lock_snapshot() != request.arrived
                                || request.arrived.reading.protected())
                        {
                            host.refuse(kind::CLIPBOARD);
                            let _ = request.done.send(());
                            continue;
                        }
                        let was_empty = subscribers.is_empty();
                        let sub =
                            subscribers
                                .entry(request.session)
                                .or_insert_with(|| Subscriber {
                                    policy: Default::default(),
                                    output: request.output,
                                });
                        match sub.policy.receive(&clip, Instant::now()) {
                            Ok(set) => {
                                if !sub.policy.active {
                                    subscribers.remove(&request.session);
                                }
                                if was_empty {
                                    sequence = unsafe { GetClipboardSequenceNumber() };
                                    changed = false;
                                }
                                if set {
                                    // Complete the write before acknowledging: Android's following PING is its paste receipt.
                                    let mut result = write(hwnd, &clip, &host, request.arrived);
                                    for _ in 0..4 {
                                        if result.is_ok() {
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_millis(10));
                                        result = write(hwnd, &clip, &host, request.arrived);
                                    }
                                    match result {
                                        Ok(n) => {
                                            echo.applied(n);
                                            sequence = n;
                                            let bytes = clip.text.as_ref().map_or(0, String::len)
                                                + clip.image.as_ref().map_or(0, String::len);
                                            tracing::info!(bytes, "clipboard in");
                                            forward(&subscribers, Some(request.session), &clip);
                                        }
                                        Err(e) => tracing::warn!("clipboard write: {e:#}"),
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::debug!("clipboard refused: {e:#}");
                                if !sub.policy.active {
                                    subscribers.remove(&request.session);
                                }
                            }
                        }
                    } else {
                        subscribers.remove(&request.session);
                    }
                    let _ = request.done.send(());
                }
                subscribers.retain(|_, subscriber| !subscriber.output.is_closed());
                if !host.has_sessions() {
                    subscribers.clear();
                }
                let mut message = MSG::default();
                unsafe {
                    while PeekMessageW(&mut message, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                        if message.message == WM_CLIPBOARDUPDATE {
                            changed = true;
                        }
                        let _ = DispatchMessageW(&message);
                    }
                }
                if !host.lock_snapshot().reading.protected()
                    && changed
                    && retry.elapsed() >= Duration::from_millis(40)
                {
                    retry = Instant::now();
                    let current = unsafe { GetClipboardSequenceNumber() };
                    if subscribers.is_empty() || current == sequence || echo.suppress(current) {
                        sequence = current;
                        changed = false;
                    } else {
                        if attempted_sequence != current {
                            progress.attempts = 0;
                            attempted_sequence = current;
                        }
                        match read(hwnd, subscribers.values().any(|s| s.policy.images), &host) {
                            Ok(clip) => {
                                progress.complete(current, false);
                                sequence = current;
                                changed = false;
                                if clip.has_content() {
                                    forward(&subscribers, None, &clip);
                                    tracing::info!(
                                        bytes = clip.text.as_ref().map_or(0, String::len)
                                            + clip.image.as_ref().map_or(0, String::len),
                                        "clipboard out"
                                    );
                                }
                            }
                            Err(ReadError::Rejected(e)) => {
                                progress.complete(current, false);
                                sequence = current;
                                changed = false;
                                tracing::debug!("clipboard content rejected: {e:#}");
                            }
                            Err(ReadError::Locked) => {
                                if progress.complete(current, true) {
                                    sequence = current;
                                    changed = false;
                                    tracing::debug!("clipboard lock retry budget exhausted");
                                }
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            Ok(())
        })();
        if let Err(e) = result {
            tracing::error!("clipboard listener: {e:#}");
        }
    });
    (tx, worker)
}
fn forward(subscribers: &HashMap<usize, Subscriber>, from: Option<usize>, clip: &Clipboard) {
    for (id, sub) in subscribers {
        if Some(*id) == from || !sub.policy.active {
            continue;
        }
        let mut clip = clip.clone();
        clip.stop = None;
        clip.accepts = None;
        if !sub.policy.images {
            clip.image = None;
        }
        if clip.has_content()
            && let Ok(message) = Message::json(kind::CLIPBOARD, &clip)
            && message.payload.len() <= CONTROL_CAP
        {
            let _ = sub.output.try_send(message);
        }
    }
}
