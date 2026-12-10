//! Small GDI presentation layer; native buttons/edits retain their accessibility and focus semantics.
use super::*;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::{Graphics::Dwm::*, System::Registry::*, UI::Controls::*};

pub fn rgb(hex: u32) -> COLORREF {
    COLORREF((hex & 255) << 16 | (hex & 0xff00) | (hex >> 16))
}
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: COLORREF,
    pub card: COLORREF,
    pub stroke: COLORREF,
    pub band: COLORREF,
    pub text: COLORREF,
    pub muted: COLORREF,
    pub accent: COLORREF,
}
impl Palette {
    pub fn new(dark: bool) -> Self {
        let values = if dark {
            [
                0x16181c, 0x23262c, 0x35383d, 0x2b2e34, 0xeef0f3, 0xa4abb5, 0x9bb7ff,
            ]
        } else {
            [
                0xf3f3f3, 0xffffff, 0xdedede, 0xe7e7e7, 0x1b1b1b, 0x62666d, 0x3d63d6,
            ]
        };
        let [bg, card, stroke, band, text, muted, accent] = values.map(rgb);
        let mut palette = Self {
            bg,
            card,
            stroke,
            band,
            text,
            muted,
            accent,
        };
        if !dark {
            unsafe {
                palette.bg = COLORREF(GetSysColor(COLOR_BTNFACE));
                palette.card = COLORREF(GetSysColor(COLOR_WINDOW));
                palette.text = COLORREF(GetSysColor(COLOR_WINDOWTEXT));
                palette.muted = COLORREF(GetSysColor(COLOR_GRAYTEXT));
                palette.stroke = mix(palette.card, COLORREF(0), 0.08);
                palette.band = mix(palette.card, COLORREF(0), 0.05);
            }
        }
        palette
    }
}
pub fn system_dark() -> bool {
    let mut value = 1u32;
    let mut size = 4;
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        );
    }
    value == 0
}
pub fn animations() -> bool {
    let mut value = windows::core::BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut value as *mut windows::core::BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    value.as_bool()
}
pub fn chrome(hwnd: HWND, dark: bool) {
    effects::defer(move || unsafe {
        let dark = dark as i32;
        let corners = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corners as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            4,
        );
        // Solid surfaces deliberately avoid backdrop composition over a live D3D swapchain.
    });
}
pub fn font(dpi: u32, size: f64, weight: i32, face: &str) -> HFONT {
    unsafe {
        CreateFontW(
            -crate::design::px(size, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            PCWSTR(wide(face).as_ptr()),
        )
    }
}
fn available(preferred: &str, fallback: &str) -> String {
    unsafe {
        let dc = GetDC(None);
        let f = font(96, 13., 400, preferred);
        let old = SelectObject(dc, f.into());
        let mut name = [0u16; 64];
        let n = GetTextFaceW(dc, Some(&mut name));
        SelectObject(dc, old);
        let _ = DeleteObject(f.into());
        let _ = ReleaseDC(None, dc);
        if n > 0
            && String::from_utf16_lossy(&name[..n.saturating_sub(1) as usize])
                .eq_ignore_ascii_case(preferred)
        {
            preferred.into()
        } else {
            fallback.into()
        }
    }
}
pub struct Theme {
    pub palette: Palette,
    pub dark: bool,
    pub body: HFONT,
    pub mono: HFONT,
    pub heading: HFONT,
    pub small: HFONT,
    pub face: String,
    pub icons: String,
    pub dpi: u32,
    pub brush: HBRUSH,
    pub field: HBRUSH,
}
impl Theme {
    pub fn new(dark: bool, dpi: u32) -> Self {
        let palette = Palette::new(dark);
        let face = available("Segoe UI Variable Text", "Segoe UI");
        let icons = available("Segoe Fluent Icons", "Segoe MDL2 Assets");
        Self {
            palette,
            dark,
            body: font(dpi, 13., 400, &face),
            mono: font(dpi, 14., 400, "Consolas"),
            heading: font(dpi, 17., 600, &face),
            small: font(dpi, 12., 400, &face),
            face,
            icons,
            dpi,
            brush: unsafe { CreateSolidBrush(palette.bg) },
            field: unsafe { CreateSolidBrush(palette.card) },
        }
    }
    pub fn d(&self, n: f64) -> i32 {
        crate::design::px(n, self.dpi)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &self,
        dc: HDC,
        s: &str,
        r: RECT,
        size: f64,
        weight: i32,
        color: COLORREF,
        flags: DRAW_TEXT_FORMAT,
    ) {
        self.draw_face(dc, s, r, size, weight, color, flags, &self.face)
    }
    #[allow(clippy::too_many_arguments)]
    fn draw_face(
        &self,
        dc: HDC,
        s: &str,
        mut r: RECT,
        size: f64,
        weight: i32,
        color: COLORREF,
        flags: DRAW_TEXT_FORMAT,
        face: &str,
    ) {
        unsafe {
            let f = font(self.dpi, size, weight, face);
            let old = SelectObject(dc, f.into());
            SetTextColor(dc, color);
            SetBkMode(dc, TRANSPARENT);
            DrawTextW(
                dc,
                &mut s.encode_utf16().collect::<Vec<_>>(),
                &mut r,
                flags | DT_NOPREFIX,
            );
            SelectObject(dc, old);
            let _ = DeleteObject(f.into());
        }
    }
    pub fn icon(&self, dc: HDC, s: &str, r: RECT, size: f64, color: COLORREF) {
        self.draw_face(
            dc,
            s,
            r,
            size,
            400,
            color,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            &self.icons,
        );
    }
}
impl Drop for Theme {
    fn drop(&mut self) {
        unsafe {
            for o in [
                self.body.into(),
                self.mono.into(),
                self.heading.into(),
                self.small.into(),
                self.brush.into(),
                self.field.into(),
            ] {
                let _ = DeleteObject(o);
            }
        }
    }
}
pub fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}
pub fn fill(dc: HDC, r: RECT, color: COLORREF) {
    unsafe {
        let b = CreateSolidBrush(color);
        FillRect(dc, &r, b);
        let _ = DeleteObject(b.into());
    }
}
pub fn rounded(dc: HDC, r: RECT, radius: i32, width: i32, color: COLORREF, stroke: COLORREF) {
    unsafe {
        let b = CreateSolidBrush(color);
        let p = CreatePen(PS_SOLID, width, stroke);
        let ob = SelectObject(dc, b.into());
        let op = SelectObject(dc, p.into());
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius * 2, radius * 2);
        SelectObject(dc, ob);
        SelectObject(dc, op);
        let _ = DeleteObject(b.into());
        let _ = DeleteObject(p.into());
    }
}
pub fn mix(a: COLORREF, b: COLORREF, t: f64) -> COLORREF {
    let mut c = 0;
    for shift in [0, 8, 16] {
        let a = ((a.0 >> shift) & 255) as f64;
        let b = ((b.0 >> shift) & 255) as f64;
        c |= ((a + (b - a) * t).round() as u32) << shift;
    }
    COLORREF(c)
}
// PUA map: https://learn.microsoft.com/windows/apps/design/iconography/segoe-fluent-icons-font
pub fn glyph(platform: crate::design::Platform) -> &'static str {
    use crate::design::Platform::*;
    match platform {
        Pc => "\u{e977}",
        Laptop => "\u{e7f8}",
        Phone => "\u{e8ea}",
        Tablet => "\u{e70a}",
        Desktop => "\u{e7f4}",
    }
}
pub fn button(
    theme: &Theme,
    draw: &DRAWITEMSTRUCT,
    label: &str,
    prominent: bool,
    selected: bool,
    icon: Option<&str>,
) {
    let p = theme.palette;
    let disabled = draw.itemState.0 & ODS_DISABLED.0 != 0;
    let focus = draw.itemState.0 & ODS_FOCUS.0 != 0;
    let hot = (draw.itemState.0 & ODS_SELECTED.0 != 0) || selected;
    let bg = if disabled {
        p.band
    } else if prominent {
        p.accent
    } else if hot {
        mix(p.card, p.accent, 0.16)
    } else {
        p.card
    };
    rounded(
        draw.hDC,
        draw.rcItem,
        theme.d(6.),
        theme.d(1.),
        bg,
        if focus || selected {
            p.accent
        } else {
            p.stroke
        },
    );
    let color = if disabled {
        p.muted
    } else if prominent {
        if theme.dark {
            rgb(0x16181c)
        } else {
            rgb(0xffffff)
        }
    } else {
        p.text
    };
    if label == "Connecting…" {
        let size = theme.d(12.);
        spinner(
            draw.hDC,
            rect(
                draw.rcItem.left + theme.d(6.),
                (draw.rcItem.bottom - size) / 2,
                size,
                size,
            ),
            color,
        );
        let mut r = draw.rcItem;
        r.left += theme.d(20.);
        theme.text(
            draw.hDC,
            label,
            r,
            12.,
            400,
            color,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    } else if let Some(icon) = icon {
        theme.icon(draw.hDC, icon, draw.rcItem, 14., color)
    } else {
        theme.text(
            draw.hDC,
            label,
            draw.rcItem,
            13.,
            if selected { 600 } else { 400 },
            color,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
    if focus {
        let mut r = draw.rcItem;
        r.left += theme.d(3.);
        r.top += theme.d(3.);
        r.right -= theme.d(3.);
        r.bottom -= theme.d(3.);
        unsafe {
            let _ = DrawFocusRect(draw.hDC, &r);
        }
    }
}
// Own the paint DC independently of state, including errors and unwinding.
pub struct Paint {
    pub dc: HDC,
    hwnd: HWND,
    ps: PAINTSTRUCT,
}
impl Paint {
    pub fn begin(hwnd: HWND) -> Self {
        let mut ps = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(hwnd, &mut ps) };
        Self { dc, hwnd, ps }
    }
}
impl Drop for Paint {
    fn drop(&mut self) {
        unsafe {
            let _ = EndPaint(self.hwnd, &self.ps);
        }
    }
}
// A surface has independent storage so synchronous Win32 painting never borrows App recursively.
pub struct Surface {
    pub parent: HWND,
    pub theme: Theme,
    pub always_dark: bool,
    pub toolbar: bool,
    pub grid: bool,
    pub placements: Vec<(HWND, RectPlacement)>,
}
#[cfg(test)]
thread_local! { static SURFACE_DROPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
impl Drop for Surface {
    fn drop(&mut self) {
        SURFACE_DROPS.with(|n| n.set(n.get() + 1));
    }
}
#[derive(Clone, Copy)]
pub struct RectPlacement(pub i32, pub i32, pub i32, pub i32);
impl Surface {
    pub fn layout(&self) {
        let dpi = self.theme.dpi;
        let fonts = [
            self.theme.body,
            self.theme.heading,
            self.theme.small,
            self.theme.mono,
        ];
        let placements = self.placements.clone();
        effects::defer(move || unsafe {
            for (h, RectPlacement(x, y, w, hgt)) in placements {
                if !IsWindow(Some(h)).as_bool() {
                    continue;
                }
                let _ = MoveWindow(
                    h,
                    crate::design::px(x as f64, dpi),
                    crate::design::px(y as f64, dpi),
                    crate::design::px(w as f64, dpi),
                    crate::design::px(hgt as f64, dpi),
                    true,
                );
                let font = match GetDlgCtrlID(h) {
                    309 => fonts[1],
                    305 | 306 | 312 => fonts[2],
                    302 => fonts[3],
                    _ => fonts[0],
                };
                SendMessageW(
                    h,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        });
    }
}
// Ownership transfers at WM_NCCREATE; failure before that leaves the Box in `pending`.
// WM_NCDESTROY reclaims it, including failed/partial construction.
#[allow(clippy::too_many_arguments)]
pub unsafe fn create_surface(
    surface: Surface,
    ex: WINDOW_EX_STYLE,
    class: PCWSTR,
    title: PCWSTR,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: Option<HWND>,
    menu: Option<HMENU>,
    instance: Option<HINSTANCE>,
) -> windows::core::Result<HWND> {
    let mut pending = Some(Box::new(RefCell::new(surface)));
    unsafe {
        CreateWindowExW(
            ex,
            class,
            title,
            style,
            x,
            y,
            width,
            height,
            parent,
            menu,
            instance,
            Some((&mut pending as *mut Option<Box<RefCell<Surface>>>).cast()),
        )
    }
}
pub fn with_surface(hwnd: HWND, f: impl FnOnce(&mut Surface)) {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<Surface>;
    assert!(!ptr.is_null());
    f(&mut unsafe { &*ptr }.borrow_mut());
}
pub struct UnfinishedWindow(pub HWND);
impl Drop for UnfinishedWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = effects::destroy(self.0);
        }
    }
}
pub unsafe extern "system" fn surface_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let c = unsafe { &*(l.0 as *const CREATESTRUCTW) };
        unsafe {
            let pending = &mut *(c.lpCreateParams as *mut Option<Box<RefCell<Surface>>>);
            let owned = Box::into_raw(pending.take().unwrap());
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, owned as isize);
        }
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let paint = (msg == WM_PAINT).then(|| Paint::begin(hwnd));
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<Surface>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr.cast_mut()));
            return DefWindowProcW(hwnd, msg, w, l);
        }
    }
    let cell = unsafe { &*ptr };
    let Ok(mut s) = cell.try_borrow_mut() else {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    };
    let p = s.theme.palette;
    match msg {
        m if m == WM_APP + 20 => {
            if unsafe { GetDlgItem(Some(hwnd), 303) }.is_ok() {
                let addr = unsafe { GetDlgItem(Some(hwnd), 306) }
                    .ok()
                    .is_some_and(|h| !text(h).is_empty());
                let code = unsafe { GetDlgItem(Some(hwnd), 305) }
                    .ok()
                    .is_some_and(|h| !text(h).is_empty());
                for (h, placement) in &mut s.placements {
                    if matches!(unsafe { GetDlgCtrlID(*h) }, 305 | 306) {
                        unsafe {
                            let _ = effects::show(
                                *h,
                                if text(*h).is_empty() {
                                    SW_HIDE
                                } else {
                                    SW_SHOW
                                },
                            );
                        }
                    }

                    let id = unsafe { GetDlgCtrlID(*h) };
                    let layout = crate::design::dialog_rows(addr, code);
                    placement.1 = match id {
                        314 | 311 => layout.code_label,
                        302 => layout.code_field,
                        305 => layout.code_error,
                        312 => layout.footnote,
                        300 | 301 => layout.buttons,
                        _ => placement.1,
                    };
                }
                s.layout();
                unsafe {
                    let mut frame = RECT::default();
                    let mut client = RECT::default();
                    if GetWindowRect(hwnd, &mut frame).is_ok()
                        && GetClientRect(hwnd, &mut client).is_ok()
                    {
                        let height = s
                            .theme
                            .d(crate::design::dialog_rows(addr, code).client_height as f64);
                        if height != client.bottom {
                            let _ = effects::position(
                                hwnd,
                                None,
                                0,
                                0,
                                frame.right - frame.left,
                                height + frame.bottom - frame.top - client.bottom,
                                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                    let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE if s.toolbar => return LRESULT(MA_NOACTIVATE as isize),
        WM_CONTEXTMENU | WM_MOUSEWHEEL if s.grid => {
            let parent = s.parent;
            drop(s);
            unsafe {
                let _ = PostMessageW(Some(parent), msg, w, l);
            }
            return LRESULT(0);
        }
        WM_COMMAND => {
            unsafe {
                let _ = PostMessageW(Some(s.parent), WM_COMMAND, w, l);
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            unsafe {
                let _ = PostMessageW(Some(s.parent), WM_COMMAND, WPARAM(DIALOG_CANCEL), LPARAM(0));
            }
            return LRESULT(0);
        }
        WM_DRAWITEM if s.toolbar || s.grid => {
            let parent = s.parent;
            drop(s);
            return unsafe { smsg(parent, msg, w, l) };
        }
        WM_DRAWITEM => {
            let d = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
            fill(d.hDC, d.rcItem, p.bg);
            button(
                &s.theme,
                d,
                &text(d.hwndItem),
                d.CtlID == DIALOG_OK as u32,
                false,
                None,
            );
            return LRESULT(1);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let id = unsafe { GetDlgCtrlID(HWND(l.0 as *mut _)) };
            let edit = matches!(id, 302 | 303);
            unsafe {
                let dc = HDC(w.0 as *mut _);
                SetTextColor(
                    dc,
                    if matches!(id, 305 | 306) {
                        if s.theme.dark {
                            rgb(0xf07178)
                        } else {
                            rgb(0xc42b1c)
                        }
                    } else if matches!(id, 310 | 311 | 312) {
                        p.muted
                    } else {
                        p.text
                    },
                );
                SetBkColor(dc, if edit { p.card } else { p.bg });
                SetBkMode(dc, if edit { OPAQUE } else { TRANSPARENT });
                return LRESULT(if edit {
                    s.theme.field.0
                } else {
                    s.theme.brush.0
                } as isize);
            }
        }
        WM_SETTINGCHANGE | WM_DPICHANGED => {
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            let theme = Theme::new(s.always_dark || system_dark(), dpi);
            let old = std::mem::replace(&mut s.theme, theme);
            s.layout();
            effects::defer(move || drop(old));
            chrome(hwnd, s.always_dark || system_dark());
            if msg == WM_DPICHANGED {
                let r = unsafe { &*(l.0 as *const RECT) };
                unsafe {
                    let _ = effects::position(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            unsafe {
                let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => unsafe {
            let dc = paint.as_ref().unwrap().dc;
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            fill(dc, r, if s.toolbar { rgb(0x292c32) } else { p.bg });
            if s.toolbar {
                rounded(
                    dc,
                    r,
                    s.theme.d(22.),
                    s.theme.d(1.),
                    rgb(0x292c32),
                    rgb(0x3c3f46),
                );
                fill(
                    dc,
                    rect(
                        s.theme.d(97.),
                        s.theme.d(10.),
                        s.theme.d(1.),
                        s.theme.d(24.),
                    ),
                    rgb(0x454850),
                );
            } else {
                for id in [302, 303] {
                    if let Ok(edit) = GetDlgItem(Some(hwnd), id) {
                        let mut r = RECT::default();
                        let _ = GetWindowRect(edit, &mut r);
                        let mut point = POINT {
                            x: r.left,
                            y: r.top,
                        };
                        let _ = ScreenToClient(hwnd, &mut point);
                        r = rect(
                            point.x - s.theme.d(10.),
                            point.y - s.theme.d(6.),
                            r.right - r.left + s.theme.d(20.),
                            s.theme.d(32.),
                        );
                        rounded(
                            dc,
                            r,
                            s.theme.d(8.),
                            s.theme.d(1.),
                            p.card,
                            if GetFocus() == edit {
                                p.accent
                            } else {
                                p.stroke
                            },
                        );
                    }
                }
            }
            return LRESULT(0);
        },
        _ => {}
    }
    drop(s); // Default nonclient handling can enter native move/size/system-menu loops.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
// Native ownerdraw BUTTON reports BN_DOUBLECLICKED. Suppress its second press/up entirely.
pub unsafe extern "system" fn single_click_button(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_LBUTTONDBLCLK => {
                let _ = SetPropW(hwnd, w!("SillSkipDoubleUp"), Some(HANDLE(1usize as *mut _)));
                return LRESULT(0);
            }
            WM_LBUTTONUP if RemovePropW(hwnd, w!("SillSkipDoubleUp")).is_ok() => return LRESULT(0),
            WM_LBUTTONDOWN | WM_CANCELMODE | WM_CAPTURECHANGED => {
                let _ = RemovePropW(hwnd, w!("SillSkipDoubleUp"));
            }
            WM_NCDESTROY => {
                let _ = RemovePropW(hwnd, w!("SillSkipDoubleUp"));
                let _ = windows::Win32::UI::Shell::RemoveWindowSubclass(
                    hwnd,
                    Some(single_click_button),
                    id,
                );
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, w, l)
    }
}
// Toolbar buttons never activate/focus: the hook keeps delivering captured input to the stream.
pub unsafe extern "system" fn toolbar_button(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    parent: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            unsafe {
                let _ = SetPropW(
                    hwnd,
                    w!("SillToolbarPressed"),
                    Some(HANDLE(1usize as *mut _)),
                );
                SetCapture(hwnd);
            }
            return LRESULT(0);
        }
        // A double-click is one activation, including owner-drawn native buttons.
        WM_LBUTTONDBLCLK => return LRESULT(0),
        WM_CANCELMODE | WM_CAPTURECHANGED => unsafe {
            let _ = RemovePropW(hwnd, w!("SillToolbarPressed"));
        },
        WM_NCDESTROY => unsafe {
            let _ = RemovePropW(hwnd, w!("SillToolbarPressed"));
            let _ =
                windows::Win32::UI::Shell::RemoveWindowSubclass(hwnd, Some(toolbar_button), _id);
        },
        WM_LBUTTONUP => {
            unsafe {
                let pressed = RemovePropW(hwnd, w!("SillToolbarPressed")).is_ok();
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let inside = crate::design::release_inside(
                    pressed,
                    l.0 as i16 as i32,
                    (l.0 >> 16) as i16 as i32,
                    r.right,
                    r.bottom,
                );
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                if !inside {
                    return LRESULT(0);
                }
                let _ = PostMessageW(
                    Some(HWND(parent as *mut _)),
                    WM_COMMAND,
                    WPARAM(GetDlgCtrlID(hwnd) as usize),
                    LPARAM(hwnd.0 as isize),
                );
            }
            return LRESULT(0);
        }
        WM_SETFOCUS => {
            unsafe {
                let _ = effects::focus(Some(HWND(parent as *mut _)));
            }
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_KEYUP | WM_CHAR | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR => {
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, w, l) }
}

pub fn spinner(dc: HDC, r: RECT, color: COLORREF) {
    let phase = (sill_core::wire::now() * 10.) as usize % 8;
    let cx = (r.left + r.right) as f64 / 2.;
    let cy = (r.top + r.bottom) as f64 / 2.;
    let radius = (r.right - r.left) as f64 * 0.38;
    let dot = ((r.right - r.left) / 8).max(2);
    for i in 0..8 {
        let a = i as f64 * std::f64::consts::TAU / 8.;
        let x = (cx + a.cos() * radius) as i32;
        let y = (cy + a.sin() * radius) as i32;
        rounded(
            dc,
            rect(x - dot / 2, y - dot / 2, dot, dot),
            dot,
            1,
            mix(
                rgb(0x23262c),
                color,
                0.2 + 0.8 * ((i + 8 - phase) % 8) as f64 / 7.,
            ),
            color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn surface() -> Surface {
        Surface {
            parent: HWND::default(),
            theme: Theme::new(true, 96),
            always_dark: true,
            toolbar: false,
            grid: false,
            placements: vec![],
        }
    }
    fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(surface_proc),
                    hInstance: GetModuleHandleW(None).unwrap().into(),
                    lpszClassName: w!("SillSurfaceLifetimeTest"),
                    ..Default::default()
                }),
                0
            );
        });
    }
    fn create(s: Surface, class: PCWSTR) -> windows::core::Result<HWND> {
        unsafe {
            create_surface(
                s,
                WINDOW_EX_STYLE(0),
                class,
                w!("test"),
                WS_OVERLAPPED,
                0,
                0,
                420,
                420,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
            )
        }
    }
    #[test]
    fn surface_reclaims_storage_on_create_failure_and_ncdestroy() {
        register();
        let s = surface();
        let dropped = SURFACE_DROPS.with(|n| n.get());
        assert!(create(s, w!("SillClassThatDoesNotExist")).is_err());
        assert_eq!(SURFACE_DROPS.with(|n| n.get()), dropped + 1);
        let s = surface();
        let dropped = SURFACE_DROPS.with(|n| n.get());
        let hwnd = create(s, w!("SillSurfaceLifetimeTest")).unwrap();
        unsafe {
            assert_ne!(GetWindowLongPtrW(hwnd, GWLP_USERDATA), 0);
            DestroyWindow(hwnd).unwrap();
            assert_eq!(SURFACE_DROPS.with(|n| n.get()), dropped + 1);
        }
    }
    #[test]
    fn partial_dialog_cleanup_destroys_its_surface() {
        register();
        let s = surface();
        let dropped = SURFACE_DROPS.with(|n| n.get());
        let hwnd = create(s, w!("SillSurfaceLifetimeTest")).unwrap();
        let failed_control = || -> windows::core::Result<()> {
            let _cleanup = UnfinishedWindow(hwnd);
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("SillMissingControlClass"),
                    w!(""),
                    WS_CHILD,
                    0,
                    0,
                    1,
                    1,
                    Some(hwnd),
                    None,
                    None,
                    None,
                )?;
            }
            Ok(())
        };
        assert!(failed_control().is_err());
        effects::flush();
        unsafe {
            assert!(!IsWindow(Some(hwnd)).as_bool());
            assert_eq!(SURFACE_DROPS.with(|n| n.get()), dropped + 1);
        }
    }
    #[test]
    fn toolbar_mouse_sequences_activate_only_once_inside_original_button() {
        unsafe {
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("test"),
                WS_OVERLAPPED,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let button = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("BUTTON"),
                w!("Capture"),
                WS_CHILD | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                28,
                28,
                Some(parent),
                Some(HMENU(CAPTURE as *mut _)),
                None,
                None,
            )
            .unwrap();
            assert!(
                SetWindowSubclass(button, Some(toolbar_button), 1, parent.0 as usize).as_bool()
            );
            let at = LPARAM((10 << 16) | 10);
            let send = |message, point| {
                SendMessageW(button, message, Some(WPARAM(0)), Some(point));
            };
            let commands = || {
                let mut msg = MSG::default();
                let mut count = 0;
                while PeekMessageW(&mut msg, Some(parent), WM_COMMAND, WM_COMMAND, PM_REMOVE)
                    .as_bool()
                {
                    assert_eq!(msg.wParam.0, CAPTURE);
                    count += 1;
                }
                count
            };
            send(WM_LBUTTONUP, at); // drag started on the stream/another button
            assert_eq!(commands(), 0);
            send(WM_LBUTTONDOWN, at);
            send(WM_LBUTTONUP, LPARAM((10 << 16) | 28)); // outside right edge
            assert_eq!(commands(), 0);
            send(WM_LBUTTONDOWN, at);
            send(WM_LBUTTONUP, at);
            send(WM_LBUTTONDBLCLK, at);
            send(WM_LBUTTONUP, at);
            assert_eq!(commands(), 1);
            send(WM_LBUTTONDOWN, at);
            send(WM_CANCELMODE, LPARAM(0));
            send(WM_LBUTTONUP, at);
            assert_eq!(commands(), 0);
            send(WM_LBUTTONDOWN, at);
            send(WM_CAPTURECHANGED, LPARAM(0));
            send(WM_LBUTTONUP, at);
            assert_eq!(commands(), 0);
            DestroyWindow(parent).unwrap();
            assert!(!IsWindow(Some(button)).as_bool());
        }
    }
}
