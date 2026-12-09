use crate::payloads::{StreamSource, Viewport};
use anyhow::Result;
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
pub fn monitor_dpi(window: HWND) -> u32 {
    unsafe {
        let mut x = 96;
        let mut y = 96;
        let _ = GetDpiForMonitor(
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &mut x,
            &mut y,
        );
        x.max(96)
    }
}
pub fn source_dpi(source: StreamSource) -> u32 {
    match source {
        StreamSource::Window { id } => monitor_dpi(hwnd(id)),
        StreamSource::Desktop {} => {
            let Ok(display) = crate::displays::selected() else {
                return 96;
            };
            display.dpi
        }
        _ => 96,
    }
}
pub fn hwnd(id: u32) -> HWND {
    HWND(id as usize as *mut _)
}
#[derive(Default)]
pub struct Sizer {
    original: Option<(u32, u32, WINDOWPLACEMENT)>,
}
impl Sizer {
    pub fn fit(
        &mut self,
        source: StreamSource,
        viewport: &Viewport,
        selecting: bool,
        activate: bool,
        destination: Option<crate::vdd::Rect>,
    ) -> Result<()> {
        let StreamSource::Window { id } = source else {
            self.restore();
            return Ok(());
        };
        if self.original.as_ref().is_some_and(|(old, _, _)| *old != id) {
            self.restore();
        }
        unsafe {
            let window = hwnd(id);
            if !crate::catalog::is_app_window(window) {
                self.restore();
                return Ok(());
            }
            // Only a source selection may restore window state. ShowWindow(SW_RESTORE)
            // can activate the window, even when the subsequent SetWindowPos cannot.
            // Keyboard-driven viewport changes must not disturb minimized/maximized state.
            if !selecting && (IsIconic(window).as_bool() || IsZoomed(window).as_bool()) {
                return Ok(());
            }
            if self.original.is_none() {
                let mut placement = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(window, &mut placement)?;
                let mut pid = 0;
                GetWindowThreadProcessId(window, Some(&mut pid));
                self.original = Some((id, pid, placement));
            }
            if IsIconic(window).as_bool() {
                tracing::info!(window = id, "restoring minimized source");
                let _ = ShowWindow(
                    window,
                    if activate {
                        SW_RESTORE
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
                if IsIconic(window).as_bool() {
                    return Ok(());
                }
            }
            if IsZoomed(window).as_bool() {
                let _ = ShowWindow(
                    window,
                    if activate {
                        SW_RESTORE
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
            }
            if let Some(dest) = destination {
                let mut current = RECT::default();
                GetWindowRect(window, &mut current)?;
                if current.left < dest.left
                    || current.top < dest.top
                    || current.right > dest.right
                    || current.bottom > dest.bottom
                {
                    SetWindowPos(
                        window,
                        None,
                        dest.left,
                        dest.top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
            }
            let dpi = monitor_dpi(window);
            let factor = dpi as f64 / 96.;
            let scale = viewport.scale.unwrap_or(1.);
            let width = (viewport.width / scale * factor).round() as i32;
            let height = (viewport.height / scale * factor).round() as i32;
            tracing::info!(vw = viewport.width, vh = viewport.height, ?viewport.scale, dpi, width, height, "fit window");
            let mut client = RECT::default();
            GetClientRect(window, &mut client)?;
            if destination.is_none()
                && ((client.right - width) as f64 / factor).abs() <= 2.
                && ((client.bottom - height) as f64 / factor).abs() <= 2.
            {
                return Ok(());
            }
            let mut current = RECT::default();
            GetWindowRect(window, &mut current)?;
            // Measure actual chrome: Win11 custom titlebars do not match classic frame metrics.
            let chrome_w = (current.right - current.left - (client.right - client.left)).max(0);
            let chrome_h = (current.bottom - current.top - (client.bottom - client.top)).max(0);
            let mut monitor = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            anyhow::ensure!(
                GetMonitorInfoW(
                    MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
                    &mut monitor,
                )
                .as_bool(),
                "monitor work area unavailable"
            );
            let work = monitor.rcWork;
            // Fit the client with a common scale when the monitor is smaller than the panel.
            let fit = ((work.right - work.left - chrome_w).max(1) as f64 / width.max(1) as f64)
                .min((work.bottom - work.top - chrome_h).max(1) as f64 / height.max(1) as f64)
                .min(1.);
            let w = ((width as f64 * fit).round() as i32 + chrome_w)
                .min(work.right - work.left)
                .max(1);
            let h = ((height as f64 * fit).round() as i32 + chrome_h)
                .min(work.bottom - work.top)
                .max(1);
            let x = current
                .left
                .clamp(work.left, (work.right - w).max(work.left));
            let y = current.top.clamp(work.top, (work.bottom - h).max(work.top));
            SetWindowPos(window, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
            repaint(id);
        }
        Ok(())
    }
    pub fn restore(&mut self) {
        if let Some((id, saved_pid, r)) = self.original.take() {
            unsafe {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd(id), Some(&mut pid));
                if IsWindow(Some(hwnd(id))).as_bool()
                    && saved_pid != 0
                    && pid == saved_pid
                    && let Err(e) = SetWindowPlacement(hwnd(id), &r)
                {
                    tracing::warn!("restore window: {e}");
                }
            }
        }
    }
}
impl Drop for Sizer {
    fn drop(&mut self) {
        self.restore();
    }
}
/// Ask the window to draw again, so capture delivers a frame at its new size.
pub fn repaint(id: u32) {
    unsafe {
        let _ = RedrawWindow(
            Some(hwnd(id)),
            None,
            None,
            RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
        );
    }
}
pub fn source_rect(source: StreamSource) -> Result<RECT> {
    unsafe {
        match source {
            StreamSource::Window { id } => {
                let mut r = RECT::default();
                windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                    hwnd(id),
                    windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut r as *mut _ as *mut _,
                    std::mem::size_of::<RECT>() as u32,
                )?;
                Ok(r)
            }
            StreamSource::Desktop {} => Ok(crate::displays::selected()?.rect),
            StreamSource::None {} => anyhow::bail!("no source"),
        }
    }
}

/// Minimized windows have an empty client/frame. Measure their restore rectangle
/// before sizing, preserving the saved minimized WINDOWPLACEMENT.
pub fn normal_rect(source: StreamSource) -> Result<RECT> {
    if let StreamSource::Window { id } = source {
        unsafe {
            if IsIconic(hwnd(id)).as_bool() {
                let mut p = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(hwnd(id), &mut p)?;
                return Ok(p.rcNormalPosition);
            }
        }
    }
    source_rect(source)
}
pub fn client_size(id: u32) -> Result<(i32, i32)> {
    unsafe {
        let window = hwnd(id);
        if IsIconic(window).as_bool() {
            let normal = normal_rect(StreamSource::Window { id })?;
            let mut chrome = RECT::default();
            AdjustWindowRectExForDpi(
                &mut chrome,
                WINDOW_STYLE(GetWindowLongW(window, GWL_STYLE) as u32),
                !GetMenu(window).0.is_null(),
                WINDOW_EX_STYLE(GetWindowLongW(window, GWL_EXSTYLE) as u32),
                monitor_dpi(window),
            )?;
            return Ok((
                (normal.right - normal.left - (chrome.right - chrome.left)).max(1),
                (normal.bottom - normal.top - (chrome.bottom - chrome.top)).max(1),
            ));
        }
        let mut client = RECT::default();
        GetClientRect(window, &mut client)?;
        Ok((client.right - client.left, client.bottom - client.top))
    }
}
