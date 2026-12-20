//! The small message in the upper left corner. It never takes focus or clicks, fades by
//! itself, and is kept out of clips. Must be used from the main thread.
use crate::{hide_from_capture, overlay_window};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Saved,
    Recording,
    Problem,
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
}

const FADE: Duration = Duration::from_millis(180);
const MARGIN: i32 = 20; // sizes are for 100% scaling
const PAD: i32 = 16;
const BAR: i32 = 4;
const GAP: i32 = 3;
const MIN_WIDTH: i32 = 240;
const MAX_WIDTH: i32 = 400;

struct Toast {
    hwnd: HWND,
    notice: Notice,
    shown: Instant,
    scale: f32,
}

thread_local!(static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) });

impl Notice {
    /// Problems have more to read.
    fn duration(&self) -> Duration {
        Duration::from_secs(if self.kind == Kind::Problem { 6 } else { 3 })
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from_le_bytes([r, g, b, 0]))
}

pub fn show(notice: Notice) {
    unsafe {
        // Real pixels, so the text is sharp on scaled monitors.
        let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        show_scaled(notice);
        SetThreadDpiAwarenessContext(old);
    }
}

unsafe fn show_scaled(notice: Notice) {
    unsafe {
        let Some(hwnd) = TOAST.with(|t| t.borrow().as_ref().map(|t| t.hwnd)).or_else(|| create()) else { return };

        // The monitor being used, next to the overlay if that is open there.
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let area = info.rcMonitor;
        let mut left = area.left;
        let mut panel = RECT::default();
        if let Some(o) = overlay_window()
            && GetWindowRect(o, &mut panel).is_ok()
            && panel.left == area.left
        {
            left = panel.right;
        }

        // Move there first: the scale depends on the monitor.
        let quiet = SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER;
        let _ = SetWindowPos(hwnd, None, left, area.top, 0, 0, quiet);
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let dc = GetDC(Some(hwnd));
        let (width, height) = layout(dc, &notice, scale, None);
        ReleaseDC(Some(hwnd), dc);

        TOAST.with(|t| *t.borrow_mut() = Some(Toast { hwnd, notice, shown: Instant::now(), scale }));
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let (x, y) = (left + px(MARGIN), area.top + px(MARGIN));
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
        SetTimer(Some(hwnd), 1, 15, None);
    }
}

unsafe fn create() -> Option<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("ClipToast");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        let instance = Some(instance.into());
        let hwnd = CreateWindowExW(style, class, w!("Clip message"), WS_POPUP, 0, 0, 1, 1, None, None, instance, None)
            .ok()?;
        hide_from_capture(hwnd);
        Some(hwnd)
    }
}

/// Measures the message and, given a size, draws it. Returns the size needed.
unsafe fn layout(dc: HDC, n: &Notice, scale: f32, size: Option<(i32, i32)>) -> (i32, i32) {
    let px = |v: i32| (v as f32 * scale).round() as i32;
    let left = px(BAR + PAD);
    let right = px(PAD);
    let mut widest = px(MIN_WIDTH);
    let mut y = px(PAD - 4);
    unsafe {
        if let Some((w, h)) = size {
            let accent = match n.kind {
                Kind::Saved => rgb(90, 200, 70),
                Kind::Recording => rgb(240, 90, 80),
                Kind::Problem => rgb(240, 180, 70),
            };
            for (color, right) in [(rgb(22, 24, 27), w), (accent, px(BAR))] {
                let brush = CreateSolidBrush(color);
                FillRect(dc, &RECT { left: 0, top: 0, right, bottom: h }, brush);
                let _ = DeleteObject(brush.into());
            }
            SetBkMode(dc, TRANSPARENT);
        }
        let lines = [(&n.title, 17, 600, rgb(234, 236, 238)), (&n.detail, 14, 400, rgb(158, 164, 172))];
        for (text, height, weight, color) in lines {
            if text.is_empty() {
                continue;
            }
            let font = CreateFontW(
                -px(height),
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
                w!("Segoe UI"),
            );
            let old = SelectObject(dc, font.into());
            let mut text: Vec<u16> = text.encode_utf16().collect();
            let format = DT_NOPREFIX | DT_WORDBREAK;
            let text_width = size.map_or(px(MAX_WIDTH), |s| s.0) - left - right;
            let mut r = RECT { left, top: y, right: left + text_width, bottom: y };
            DrawTextW(dc, &mut text, &mut r, format | DT_CALCRECT);
            if size.is_some() {
                SetTextColor(dc, color);
                DrawTextW(dc, &mut text, &mut r, format);
            }
            widest = widest.max(r.right + right);
            y = r.bottom + px(GAP);
            SelectObject(dc, old);
            let _ = DeleteObject(font.into());
        }
    }
    (widest, y - px(GAP) + px(PAD - 3))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let current = || TOAST.with(|t| t.borrow().as_ref().map(|t| (t.notice.clone(), t.shown, t.scale)));
    unsafe {
        match msg {
            WM_TIMER => {
                let Some((notice, shown, _)) = current() else { return LRESULT(0) };
                let (age, total) = (shown.elapsed(), notice.duration());
                if age >= total {
                    let _ = KillTimer(Some(hwnd), 1);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    return LRESULT(0);
                }
                let nearest_end = age.min(total - age);
                let alpha = (nearest_end.as_secs_f32() / FADE.as_secs_f32()).min(1.0);
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), (alpha * 245.0) as u8, LWA_ALPHA);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                if let Some((notice, _, scale)) = current() {
                    layout(dc, &notice, scale, Some((r.right, r.bottom)));
                }
                let _ = EndPaint(hwnd, &ps);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    LRESULT(0)
}
