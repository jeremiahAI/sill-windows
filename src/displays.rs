use std::sync::{
    RwLock,
    atomic::AtomicBool,
    atomic::{AtomicUsize, Ordering},
};
static DISPLAYS: RwLock<Vec<Display>> = RwLock::new(Vec::new());
use windows::{
    Win32::{Foundation::*, Graphics::Gdi::*},
    core::BOOL,
};
static ANNOUNCED: AtomicBool = AtomicBool::new(false);
static SELECTED: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone)]
pub struct Display {
    pub handle: usize,
    pub rect: RECT,
    pub name: String,
    pub primary: bool,
    pub dpi: u32,
}
unsafe extern "system" fn enumerate(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    unsafe {
        let list = &mut *(data.0 as *mut Vec<Display>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(h, &mut info.monitorInfo).as_bool() {
            let n = info
                .szDevice
                .iter()
                .position(|v| *v == 0)
                .unwrap_or(info.szDevice.len());
            let mut dpi = 96;
            let mut y = 96;
            let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(
                h,
                windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI,
                &mut dpi,
                &mut y,
            );
            list.push(Display {
                dpi: dpi.max(96),
                handle: h.0 as usize,
                rect: info.monitorInfo.rcMonitor,
                name: String::from_utf16_lossy(&info.szDevice[..n]),
                primary: info.monitorInfo.dwFlags & 1 != 0,
            });
        }
        BOOL(1)
    }
}
pub fn enumerate_all() -> Vec<Display> {
    let mut v: Vec<Display> = vec![];
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enumerate),
            LPARAM(&mut v as *mut _ as isize),
        );
    }
    v.sort_by_key(|d| (!d.primary, d.rect.left, d.rect.top));
    v
}
pub fn refresh() -> Vec<Display> {
    let staging = crate::vdd::device_name()
        .and_then(|id| crate::vdd::adapter(&id))
        .ok();
    let v: Vec<_> = enumerate_all()
        .into_iter()
        .filter(|d| staging.as_ref() != Some(&d.name))
        .collect();
    let mut cached = DISPLAYS.write().unwrap();
    if !ANNOUNCED.swap(true, Ordering::AcqRel) || cached.len() != v.len() {
        tracing::info!(count = v.len(), "display count");
    }
    *cached = v.clone();
    v
}
pub fn list() -> Vec<Display> {
    DISPLAYS.read().unwrap().clone()
}
pub fn index_for(n: usize) -> usize {
    SELECTED.load(Ordering::Acquire).min(n.saturating_sub(1))
}
pub fn selected_index() -> usize {
    index_for(DISPLAYS.read().unwrap().len())
}
pub fn selected() -> anyhow::Result<Display> {
    let displays = DISPLAYS.read().unwrap();
    displays
        .get(index_for(displays.len()))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no displays"))
}
pub fn next() {
    let n = refresh().len().max(1);
    let mut current = SELECTED.load(Ordering::Acquire);
    loop {
        let next = crate::stage2::next_display_index(current, n);
        match SELECTED.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}
