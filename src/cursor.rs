use crate::{
    payloads::StreamSource,
    session::Host,
    stage2,
    wire::{Message, kind},
};
use anyhow::{Result, ensure};
use std::{
    io::Cursor,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use windows::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
fn draw(icon: HICON, w: i32, h: i32, white: bool) -> Result<Vec<u8>> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.0.is_null(), "cursor DC");
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut ptr, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(e.into());
            }
        };
        let old = SelectObject(dc, bitmap.into());
        std::ptr::write_bytes(ptr, if white { 255 } else { 0 }, (w * h * 4) as usize);
        let result = DrawIconEx(dc, 0, 0, icon, w, h, 0, None, DI_NORMAL).map(|_| {
            let _ = GdiFlush();
            std::slice::from_raw_parts(ptr as *const u8, (w * h * 4) as usize).to_vec()
        });
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        Ok(result?)
    }
}
fn render(cursor: HCURSOR) -> Result<(u32, u32, u32, u32, Vec<u8>)> {
    unsafe {
        let icon = HICON(cursor.0);
        let mut info = ICONINFO::default();
        GetIconInfo(icon, &mut info)?;
        let result = (|| -> Result<_> {
            let mut bitmap = BITMAP::default();
            let mono = info.hbmColor.0.is_null();
            ensure!(
                GetObjectW(
                    if mono { info.hbmMask } else { info.hbmColor }.into(),
                    std::mem::size_of::<BITMAP>() as i32,
                    Some(&mut bitmap as *mut _ as *mut _)
                ) != 0,
                "cursor bitmap"
            );
            let w = bitmap.bmWidth;
            let h = if mono {
                bitmap.bmHeight / 2
            } else {
                bitmap.bmHeight
            };
            ensure!(
                (1..=512).contains(&w) && (1..=512).contains(&h),
                "cursor dimensions"
            );
            let mut pixels = draw(icon, w, h, false)?;
            if !pixels.chunks_exact(4).any(|p| p[3] != 0) || mono {
                let white = draw(icon, w, h, true)?;
                // Rendering against both backgrounds recovers legacy AND/XOR transparency.
                // Inverting monochrome pixels cannot be represented in PNG; use opaque white.
                for (b, w) in pixels.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
                    let transparency = (0..3)
                        .map(|i| w[i].saturating_sub(b[i]))
                        .max()
                        .unwrap_or(255);
                    b[3] = 255 - transparency;
                    if b[3] != 0 {
                        for c in &mut b[..3] {
                            *c = (u32::from(*c) * 255 / u32::from(255 - transparency)).min(255)
                                as u8;
                        }
                    }
                }
            } else {
                for p in pixels.chunks_exact_mut(4) {
                    if p[3] > 0 {
                        for i in 0..3 {
                            p[i] = (u32::from(p[i]) * 255 / u32::from(p[3])).min(255) as u8;
                        }
                    }
                }
            }
            for p in pixels.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            let image = image::RgbaImage::from_raw(w as u32, h as u32, pixels).unwrap();
            let mut out = Cursor::new(vec![]);
            image.write_to(&mut out, image::ImageFormat::Png)?;
            Ok((
                info.xHotspot,
                info.yHotspot,
                w as u32,
                h as u32,
                out.into_inner(),
            ))
        })();
        if !info.hbmColor.0.is_null() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.0.is_null() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        result
    }
}
pub fn start(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !host.shutdown.load(Ordering::Acquire) {
            if host.has_sessions() && !host.lock_snapshot().reading.protected() {
                let source = host.desired.lock().unwrap().source;
                if !matches!(source, StreamSource::None {}) {
                    let mut ci = CURSORINFO {
                        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    unsafe {
                        if GetCursorInfo(&mut ci).is_ok()
                            && (ci.flags.0 & CURSOR_SHOWING.0) != 0
                            && let Ok(rect) = crate::sizer::source_rect(source)
                        {
                            let p = ci.ptScreenPos;
                            let over = p.x >= rect.left
                                && p.x < rect.right
                                && p.y >= rect.top
                                && p.y < rect.bottom
                                && match source {
                                    StreamSource::Window { id } => {
                                        let hit = WindowFromPoint(p);
                                        let target = crate::sizer::hwnd(id);
                                        GetAncestor(hit, GA_ROOT) == target
                                            || GetAncestor(hit, GA_ROOTOWNER) == target
                                    }
                                    _ => true,
                                };
                            if over && let Ok((x, y, w, h, png)) = render(ci.hCursor) {
                                // System cursor metrics reflect system cursor DPI, independent of target monitor.
                                let scale = GetSystemMetrics(SM_CXCURSOR).max(32) as f32 / 32.;
                                if let Ok(blob) = stage2::cursor_blob(
                                    x as f32 / scale,
                                    y as f32 / scale,
                                    w as f32 / scale,
                                    h as f32 / scale,
                                    &png,
                                ) {
                                    host.publish("cursor", Message::new(kind::CURSOR_SHAPE, blob));
                                }
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(33));
        }
    })
}
