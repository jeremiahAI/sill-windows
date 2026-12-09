use crate::{
    payloads::{StreamSource, WindowInfo},
    session::Host,
    sizer,
    wire::{Message, kind},
};
use anyhow::{Result, ensure};
use image::{DynamicImage, ImageFormat, RgbaImage};
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Storage::{
            FileSystem::*,
            Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        },
        System::{Console::GetConsoleWindow, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, PCWSTR, PWSTR},
};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
/// The process that owns a window's content. UWP apps are framed by ApplicationFrameHost;
/// their content (and sound) belongs to the hosted CoreWindow's process.
/// Zero means unavailable: retry after restore or after the hosted content reattaches.
pub fn content_pid(window: HWND) -> u32 {
    unsafe extern "system" fn core_child(child: HWND, param: LPARAM) -> BOOL {
        unsafe {
            let found = &mut *(param.0 as *mut (u32, u32));
            let mut class = [0u16; 64];
            let n = GetClassNameW(child, &mut class).max(0) as usize;
            let mut pid = 0;
            GetWindowThreadProcessId(child, Some(&mut pid));
            if String::from_utf16_lossy(&class[..n]) == "Windows.UI.Core.CoreWindow"
                && pid != 0
                && pid != found.0
            {
                found.1 = pid;
                return BOOL(0);
            }
            BOOL(1)
        }
    }
    unsafe {
        if IsIconic(window).as_bool() {
            return 0;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let mut class = [0u16; 64];
        let n = GetClassNameW(window, &mut class).max(0) as usize;
        if pid == 0 || n == 0 {
            return 0;
        }
        if String::from_utf16_lossy(&class[..n]) == "ApplicationFrameWindow" {
            let mut found = (pid, 0u32);
            let _ = EnumChildWindows(
                Some(window),
                Some(core_child),
                LPARAM(&mut found as *mut _ as isize),
            );
            // Never capture/cache the frame host when its CoreWindow is detached.
            pid = found.1;
        }
        if IsIconic(window).as_bool() { 0 } else { pid }
    }
}
unsafe extern "system" fn enumerate(window: HWND, param: LPARAM) -> BOOL {
    unsafe {
        let windows = &mut *(param.0 as *mut Vec<WindowInfo>);
        let id = window.0 as usize;
        if window == GetConsoleWindow()
            || id > u32::MAX as usize
            || !IsWindowVisible(window).as_bool()
            || GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
        {
            return BOOL(1);
        }
        if !is_app_window(window) {
            return BOOL(1);
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let title = window_title(window);
        let Ok(rect) = catalog_rect(window) else {
            return BOOL(1);
        };
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return BOOL(1);
        };
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        if result.is_err() {
            return BOOL(1);
        }
        let path = String::from_utf16_lossy(&path[..len as usize]);
        let app_name = file_description(&path)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                std::path::Path::new(&path)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into()
            });
        let dpi = sizer::monitor_dpi(window) as f64 / 96.;
        windows.push(WindowInfo {
            id: id as u32,
            title,
            app_name,
            bundle_id: path,
            width: ((rect.right - rect.left) as f64 / dpi).round() as i32,
            height: ((rect.bottom - rect.top) as f64 / dpi).round() as i32,
        });
        BOOL(1)
    }
}
fn window_title(window: HWND) -> String {
    unsafe {
        let mut title = vec![0u16; (GetWindowTextLengthW(window).max(0) + 1) as usize];
        let n = GetWindowTextW(window, &mut title).max(0) as usize;
        String::from_utf16_lossy(&title[..n])
    }
}
/// DWM bounds of iconic windows can be empty or the tiny minimized icon rectangle.
/// Use the saved normal placement for catalog eligibility and dimensions only.
fn catalog_rect(window: HWND) -> Result<RECT> {
    unsafe {
        if IsIconic(window).as_bool() {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(window, &mut placement)?;
            Ok(placement.rcNormalPosition)
        } else {
            sizer::source_rect(StreamSource::Window {
                id: window.0 as usize as u32,
            })
        }
    }
}
/// Revalidate at the point of use, including before any resize (HWNDs can disappear).
pub fn is_app_window(window: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(window)).as_bool()
            || !IsWindowVisible(window).as_bool()
            || GetAncestor(window, GA_ROOT) != window
            || window == GetConsoleWindow()
        {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return false;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(window, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4).is_ok()
            && cloaked != 0
            && !IsIconic(window).as_bool()
        {
            return false;
        }
        let mut class = [0u16; 256];
        let n = GetClassNameW(window, &mut class).max(0) as usize;
        let Ok(rect) = catalog_rect(window) else {
            return false;
        };
        crate::window_policy::is_app_window(
            GetWindowLongW(window, GWL_STYLE) as u32,
            GetWindowLongW(window, GWL_EXSTYLE) as u32,
            GetWindow(window, GW_OWNER).is_ok_and(|w| !w.0.is_null()),
            &String::from_utf16_lossy(&class[..n]),
            &window_title(window),
            rect.right - rect.left,
            rect.bottom - rect.top,
        )
    }
}
unsafe fn file_description(path: &str) -> Option<String> {
    unsafe {
        let path = wide(path);
        let size = GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast()).ok()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0;
        let translations = wide("\\VarFileInfo\\Translation");
        if !VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(translations.as_ptr()),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            || len < 4
        {
            return None;
        }
        let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
        let query = wide(&format!(
            "\\StringFileInfo\\{:04x}{:04x}\\FileDescription",
            pair[0], pair[1]
        ));
        if !VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(query.as_ptr()),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            || len < 2
        {
            return None;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
            ptr as *const u16,
            len as usize - 1,
        )))
    }
}
pub fn list() -> Result<Vec<WindowInfo>> {
    let mut windows = vec![];
    unsafe {
        EnumWindows(Some(enumerate), LPARAM(&mut windows as *mut _ as isize))?;
    }
    Ok(windows)
}
fn dib<F>(width: i32, height: i32, keep_alpha: bool, draw: F) -> Result<RgbaImage>
where
    F: FnOnce(HDC) -> Result<()>,
{
    ensure!(width > 0 && height > 0, "empty DIB dimensions");
    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= isize::MAX as usize)
        .ok_or_else(|| anyhow::anyhow!("DIB dimensions overflow"))?;
    unsafe {
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.0.is_null(), "CreateCompatibleDC");
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(e.into());
            }
        };
        if pixels.is_null() {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            anyhow::bail!("CreateDIBSection returned no pixels");
        }
        let old = SelectObject(dc, bitmap.into());
        let result = draw(dc).map(|_| {
            let mut rgba = std::slice::from_raw_parts(pixels as *const u8, byte_len).to_vec();
            let has_alpha = keep_alpha && rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
                if !has_alpha {
                    p[3] = 255;
                }
            }
            RgbaImage::from_raw(width as u32, height as u32, rgba).unwrap()
        });
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        result
    }
}
pub fn print_thumbnail(id: u32) -> Result<Vec<u8>> {
    let r = sizer::source_rect(StreamSource::Window { id })?;
    let image = dib(r.right - r.left, r.bottom - r.top, false, |dc| unsafe {
        ensure!(
            PrintWindow(sizer::hwnd(id), dc, PRINT_WINDOW_FLAGS(2)).as_bool(),
            "PrintWindow failed"
        );
        Ok(())
    })?;
    jpeg(DynamicImage::ImageRgba8(image))
}
pub fn jpeg(image: DynamicImage) -> Result<Vec<u8>> {
    let image = image.thumbnail(416, 264).to_rgb8();
    let mut bytes = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 70)
        .encode_image(&DynamicImage::ImageRgb8(image))?;
    Ok(bytes)
}
fn icon(path: &str) -> Result<Vec<u8>> {
    unsafe {
        let path = wide(path);
        let mut icon = HICON::default();
        ensure!(
            ExtractIconExW(PCWSTR(path.as_ptr()), 0, Some(&mut icon), None, 1) == 1
                && !icon.0.is_null(),
            "ExtractIconExW"
        );
        let result = dib(64, 64, true, |dc| {
            DrawIconEx(dc, 0, 0, icon, 64, 64, 0, None, DI_NORMAL)?;
            Ok(())
        });
        let _ = DestroyIcon(icon);
        let mut bytes = Cursor::new(vec![]);
        DynamicImage::ImageRgba8(result?).write_to(&mut bytes, ImageFormat::Png)?;
        Ok(bytes.into_inner())
    }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Err(e) = crate::capture::initialize() {
            tracing::error!("catalog initialization: {e:#}");
            return;
        }
        let mut last_poll = Instant::now() - Duration::from_secs(2);
        let mut windows: Vec<WindowInfo> = vec![];
        let mut refreshed = HashMap::<u32, Instant>::new();
        let mut icons = HashSet::new();
        let gpu = crate::capture::Device::new().ok();
        let mut epoch = host.lock_snapshot().epoch;
        let mut fresh = false;
        while !host.shutdown.load(Ordering::Acquire) {
            let gate = host.lock_snapshot();
            if gate.reading.locked() {
                host.reconcile_lock(&[]);
                fresh = false;
                windows.clear();
                refreshed.clear();
                last_poll = Instant::now() - Duration::from_secs(2);
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            if gate.epoch != epoch {
                epoch = gate.epoch;
                fresh = false;
                refreshed.clear();
                last_poll = Instant::now() - Duration::from_secs(2);
            }
            if last_poll.elapsed() >= Duration::from_secs(1) {
                last_poll = Instant::now();
                if let Ok(mut next) = list() {
                    if host.lock_snapshot() != gate {
                        continue;
                    }
                    let first = !fresh;
                    fresh = true;
                    next.sort_by_key(|w| {
                        windows
                            .iter()
                            .position(|old| old.id == w.id)
                            .unwrap_or(usize::MAX)
                    });
                    if first || windows != next {
                        windows = next;
                        host.catalog.send_replace(windows.clone());
                        icons.retain(|bundle| windows.iter().any(|w| &w.bundle_id == bundle));
                        refreshed.retain(|id, _| windows.iter().any(|w| w.id == *id));
                        host.media.lock().unwrap().retain(|key, _| {
                            windows.iter().any(|w| {
                                key == &format!("thumb:{}", w.id)
                                    || key == &format!("icon:{}", w.bundle_id)
                            })
                        });
                        let source = host.desired.lock().unwrap().source;
                        if let StreamSource::Window { id } = source
                            && !windows.iter().any(|w| w.id == id)
                            && !host.waiting_for_unlock_catalog()
                        {
                            host.select(StreamSource::None {});
                        }
                    }
                }
            }
            if fresh {
                host.reconcile_lock_at(&windows.iter().map(|w| w.id).collect::<Vec<_>>(), gate);
            }
            if !host.lock_snapshot().reading.protected()
                && host.has_sessions()
                && let Some(w) = windows
                    .iter()
                    .filter(|w| {
                        refreshed
                            .get(&w.id)
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
                    })
                    .min_by_key(|w| refreshed.get(&w.id).copied())
            {
                refreshed.insert(w.id, Instant::now());
                // Keep the last good thumbnail while minimized; a newly discovered iconic
                // window uses the app icon until it has been restored and captured.
                if !unsafe { IsIconic(sizer::hwnd(w.id)).as_bool() } {
                    let thumb = gpu.as_ref().map_or_else(
                        || print_thumbnail(w.id),
                        |d| {
                            crate::capture::thumbnail(d, w.id, &host).or_else(|e| {
                                if host.lock_snapshot().reading.protected() {
                                    Err(e)
                                } else {
                                    print_thumbnail(w.id)
                                }
                            })
                        },
                    );
                    match thumb {
                        Ok(jpeg) => {
                            let mut bytes = w.id.to_be_bytes().to_vec();
                            bytes.extend(jpeg);
                            host.media.lock().unwrap().insert(
                                format!("thumb:{}", w.id),
                                Message::new(kind::THUMBNAIL, bytes),
                            );
                        }
                        Err(e) => tracing::debug!("thumbnail {}: {e:#}", w.id),
                    }
                }
                if icons.insert(w.bundle_id.clone())
                    && let Ok(png) = icon(&w.bundle_id)
                {
                    let bytes = w.bundle_id.as_bytes();
                    if let Ok(len) = u16::try_from(bytes.len()) {
                        let mut payload = len.to_be_bytes().to_vec();
                        payload.extend(bytes);
                        payload.extend(png);
                        host.media.lock().unwrap().insert(
                            format!("icon:{}", w.bundle_id),
                            Message::new(kind::APP_ICON, payload),
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(333));
        }
    })
}
