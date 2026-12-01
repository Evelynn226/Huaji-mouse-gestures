use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
    Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, CreateSolidBrush, DeleteDC,
        DeleteObject, DrawTextW, FillRect, GdiFlush, GetGlyphIndicesW, GetMonitorInfoW,
        MonitorFromPoint, SelectObject, SetBkMode, SetTextColor, AC_SRC_OVER, ANTIALIASED_QUALITY,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DEFAULT_CHARSET, DIB_RGB_COLORS,
        DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, GDI_ERROR,
        GGI_MARK_NONEXISTING_GLYPHS, HDC, HGDIOBJ, LOGFONTW, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{
            GetDpiForWindow, SetThreadDpiAwarenessContext, SystemParametersInfoForDpi,
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos,
            UnregisterClassW, UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE,
            NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, ULW_ALPHA, WM_CLOSE, WM_ERASEBKGND,
            WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
};

const MAX_NAME_CHARS: usize = 160;
const TEXT_FLAGS: u32 = DT_SINGLELINE | DT_NOPREFIX;
const NAVY: u32 = 0x003F_2715; // COLORREF: RGB(21, 39, 63).
const WHITE: u32 = 0x00FF_FFFF;

/// The window belongs to the controller's message-loop thread. The controller
/// decides whether to show it and when to hide it; this window owns no timer.
pub(super) struct Toast {
    hwnd: HWND,
    _class: WindowClass,
}

impl Toast {
    pub(super) fn new() -> io::Result<Self> {
        let _dpi = PhysicalDpi::enter()?;
        let class = WindowClass::register()?;
        // Layered + transparent passes mouse input through even for opaque
        // pixels and when the window underneath belongs to another thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW,
                class.name.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                class.instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            hwnd,
            _class: class,
        })
    }

    pub(super) fn hide(&mut self) {
        unsafe {
            SetWindowPos(
                self.hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }

    pub(super) fn show(&mut self, point: POINT, name: &str) {
        if self.try_show(point, name).is_none() {
            self.hide();
        }
    }

    fn try_show(&self, point: POINT, name: &str) -> Option<()> {
        let text = label(name);
        if text.is_empty() {
            return None;
        }
        let _dpi = PhysicalDpi::enter().ok()?;
        let work = monitor_work_area(point)?;
        // Move the hidden HWND onto the chosen monitor before querying its DPI.
        // This avoids inferring monitor DPI from the foreground window or from
        // GetDpiForMonitor, which is not intended for per-monitor-aware threads.
        let moved = unsafe {
            SetWindowPos(
                self.hwnd,
                null_mut(),
                midpoint(work.left, work.right),
                midpoint(work.top, work.bottom),
                1,
                1,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOZORDER,
            )
        };
        if moved == 0 {
            return None;
        }
        let dpi = match unsafe { GetDpiForWindow(self.hwnd) } {
            0 => 96,
            dpi => dpi.min(768),
        };
        let dc = MemoryDc::new()?;
        let font = label_font(&dc, dpi, &text)?;
        let _font = dc.select(&font)?;
        let (size, mut text_rect) = measure(dc.0, &text, work, dpi)?;
        let origin = place(point, work, size, scale(16, dpi))?;
        let bmp = bitmap(dc.0, size)?;
        let _bitmap = dc.select(&bmp)?;
        let brush = GdiObject::new(unsafe { CreateSolidBrush(NAVY) })?;
        let frame = RECT {
            left: 0,
            top: 0,
            right: size.cx,
            bottom: size.cy,
        };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 245,
            // GDI need not preserve the DIB's alpha byte; blend RGB uniformly.
            AlphaFormat: 0,
        };
        // The DC, selected bitmap/font, and all buffers live through these calls.
        // UpdateLayeredWindow publishes a complete frame; the WndProc never owns
        // or borrows Rust state, even during synchronous Win32 messages.
        unsafe {
            if FillRect(dc.0, &frame, brush.0) == 0 {
                return None;
            }
            SetBkMode(dc.0, TRANSPARENT as i32);
            SetTextColor(dc.0, WHITE);
            if DrawTextW(
                dc.0,
                text.as_ptr(),
                text.len() as i32,
                &mut text_rect,
                TEXT_FLAGS | DT_VCENTER | DT_END_ELLIPSIS,
            ) == 0
                || GdiFlush() == 0
                || UpdateLayeredWindow(
                    self.hwnd,
                    null_mut(),
                    &origin,
                    &size,
                    dc.0,
                    &source,
                    0,
                    &blend,
                    ULW_ALPHA,
                ) == 0
            {
                return None;
            }
            (SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            ) != 0)
                .then_some(())
        }
    }
}

impl Drop for Toast {
    fn drop(&mut self) {
        // _class unregisters only after the window is destroyed.
        unsafe { DestroyWindow(self.hwnd) };
    }
}

struct WindowClass {
    instance: HINSTANCE,
    name: Vec<u16>,
}

impl WindowClass {
    fn register() -> io::Result<Self> {
        static NEXT_CLASS: AtomicU32 = AtomicU32::new(0);
        let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
        let name: Vec<_> = format!("Huaji.GestureToast.{id}")
            .encode_utf16()
            .chain([0])
            .collect();
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null() {
                return Err(io::Error::last_os_error());
            }
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: name.as_ptr(),
            };
            if RegisterClassW(&class) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { instance, name })
        }
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        unsafe { UnregisterClassW(self.name.as_ptr(), self.instance) };
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_CLOSE => 0, // The controller is the sole window owner.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    fn enter() -> io::Result<Self> {
        let mut previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_null() {
            previous =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) };
        }
        if previous.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(previous))
        }
    }
}

impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct MemoryDc(HDC);
struct GdiObject(HGDIOBJ);
struct Selection<'a> {
    dc: &'a MemoryDc,
    _object: &'a GdiObject,
    previous: HGDIOBJ,
}

impl MemoryDc {
    fn new() -> Option<Self> {
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        (!dc.is_null()).then_some(Self(dc))
    }

    fn select<'a>(&'a self, object: &'a GdiObject) -> Option<Selection<'a>> {
        let previous = unsafe { SelectObject(self.0, object.0) };
        if previous.is_null() || previous as isize == GDI_ERROR as isize {
            return None;
        }
        Some(Selection {
            dc: self,
            _object: object,
            previous,
        })
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        unsafe { DeleteDC(self.0) };
    }
}

impl GdiObject {
    fn new(handle: HGDIOBJ) -> Option<Self> {
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for GdiObject {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

impl Drop for Selection<'_> {
    fn drop(&mut self) {
        unsafe { SelectObject(self.dc.0, self.previous) };
    }
}

fn bitmap(dc: HDC, size: SIZE) -> Option<GdiObject> {
    let mut info: BITMAPINFO = unsafe { zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size.cx,
        biHeight: -size.cy,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..info.bmiHeader
    };
    let mut bits = null_mut();
    GdiObject::new(unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) })
}

fn label(name: &str) -> Vec<u16> {
    let mut text = Vec::new();
    let mut chars = name.trim().chars();
    for ch in chars.by_ref().take(MAX_NAME_CHARS) {
        let ch = if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            ch
        };
        text.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
    if chars.next().is_some() {
        text.push('…' as u16);
    }
    text
}

fn label_font(dc: &MemoryDc, dpi: u32, text: &[u16]) -> Option<GdiObject> {
    let mut metrics: NONCLIENTMETRICSW = unsafe { zeroed() };
    metrics.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
    let has_ui_font = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
            0,
            dpi,
        ) != 0
    };
    let ui_font = has_ui_font
        .then(|| GdiObject::new(unsafe { CreateFontIndirectW(&metrics.lfMessageFont) }))
        .flatten();
    let has_glyphs = ui_font
        .as_ref()
        .and_then(|font| dc.select(font))
        .is_some_and(|_selection| covers_han(dc.0, text));
    if has_glyphs {
        return ui_font;
    }

    // E.g. a Western UI face may not directly cover the built-in Chinese names.
    // GDI can also substitute or link fonts if YaHei is not installed.
    let mut fallback: LOGFONTW = unsafe { zeroed() };
    fallback.lfHeight = -scale(16, dpi);
    fallback.lfWeight = 400;
    fallback.lfCharSet = DEFAULT_CHARSET;
    fallback.lfQuality = ANTIALIASED_QUALITY;
    for (slot, unit) in fallback
        .lfFaceName
        .iter_mut()
        .zip("Microsoft YaHei UI".encode_utf16())
    {
        *slot = unit;
    }
    GdiObject::new(unsafe { CreateFontIndirectW(&fallback) }).or(ui_font)
}

fn covers_han(dc: HDC, text: &[u16]) -> bool {
    let han: Vec<_> = text
        .iter()
        .copied()
        .filter(|ch| matches!(ch, 0x3400..=0x9FFF | 0xF900..=0xFAFF))
        .collect();
    if han.is_empty() {
        return true;
    }
    let mut glyphs = [0; MAX_NAME_CHARS];
    let count = unsafe {
        GetGlyphIndicesW(
            dc,
            han.as_ptr(),
            han.len() as i32,
            glyphs.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        )
    };
    count == han.len() as u32 && !glyphs[..han.len()].contains(&u16::MAX)
}

fn monitor_work_area(point: POINT) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let work = info.rcWork;
        (work.left < work.right && work.top < work.bottom).then_some(work)
    }
}

fn measure(dc: HDC, text: &[u16], work: RECT, dpi: u32) -> Option<(SIZE, RECT)> {
    let max_width = work.right.saturating_sub(work.left).min(scale(320, dpi));
    let max_height = work.bottom.saturating_sub(work.top).min(scale(96, dpi));
    let mut measured: RECT = unsafe { zeroed() };
    // Use DrawText for both measurement and drawing so font linking and widths
    // agree. The draw pass adds an ellipsis if the single line exceeds its box.
    if unsafe {
        DrawTextW(
            dc,
            text.as_ptr(),
            text.len() as i32,
            &mut measured,
            TEXT_FLAGS | DT_CALCRECT,
        )
    } <= 0
        || measured.right <= 0
        || measured.bottom <= 0
        || measured.bottom > max_height
    {
        return None;
    }
    let pad_x = scale(12, dpi).min((max_width - 1) / 2);
    let pad_y = scale(7, dpi).min((max_height - measured.bottom) / 2);
    let size = SIZE {
        cx: measured.right.min(max_width - 2 * pad_x) + 2 * pad_x,
        cy: measured.bottom + 2 * pad_y,
    };
    Some((
        size,
        RECT {
            left: pad_x,
            top: pad_y,
            right: size.cx - pad_x,
            bottom: size.cy - pad_y,
        },
    ))
}

fn scale(dip: i32, dpi: u32) -> i32 {
    ((dip * dpi as i32 + 48) / 96).max(1)
}

fn midpoint(start: i32, end: i32) -> i32 {
    let start = i64::from(start);
    (start + (i64::from(end) - start) / 2) as i32
}

/// Place a physical-pixel box within one monitor's half-open work area.
fn place(point: POINT, work: RECT, size: SIZE, gap: i32) -> Option<POINT> {
    let x = place_axis(point.x, work.left, work.right, size.cx, gap)?;
    let y = place_axis(point.y, work.top, work.bottom, size.cy, gap)?;
    let covers_point =
        x <= point.x && point.x < x + size.cx && y <= point.y && point.y < y + size.cy;
    (!covers_point).then_some(POINT { x, y })
}

fn place_axis(cursor: i32, start: i32, end: i32, extent: i32, gap: i32) -> Option<i32> {
    let (cursor, start, end, extent, gap) = (
        i64::from(cursor),
        i64::from(start),
        i64::from(end),
        i64::from(extent),
        i64::from(gap.max(0)),
    );
    let last = end - extent;
    if extent <= 0 || last < start {
        return None;
    }
    // Clamp to the half-open work area before comparing. Prefer the right/bottom
    // side, then try flipping. If both lack space, give up the gap before
    // allowing the toast to share this axis with the pointer.
    let after = (cursor + gap.max(1)).clamp(start, last);
    let before = (cursor - gap - extent).clamp(start, last);
    let origin = if after > cursor && after - cursor >= gap {
        after
    } else if before + extent <= cursor && cursor - (before + extent) >= gap {
        before
    } else if after > cursor {
        after
    } else if before + extent <= cursor {
        before
    } else {
        after
    };
    Some(origin as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible};

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn native_toast_shows_and_hides_without_activation() {
        let _dpi = PhysicalDpi::enter().expect("set per-monitor DPI awareness");
        let mut toast = Toast::new().expect("create the toast HWND");
        let work = monitor_work_area(POINT { x: 0, y: 0 }).expect("get a monitor work area");
        let point = POINT {
            x: midpoint(work.left, work.right),
            y: midpoint(work.top, work.bottom),
        };

        assert_eq!(unsafe { IsWindowVisible(toast.hwnd) }, 0);
        toast.show(point, "向左划：后退");
        assert_ne!(unsafe { IsWindowVisible(toast.hwnd) }, 0);
        assert_ne!(unsafe { GetForegroundWindow() }, toast.hwnd);
        // WindowFromPoint is not a proxy for cross-thread mouse dispatch, so
        // do not assert its result or simulate any hardware input here.
        toast.hide();
        assert_eq!(unsafe { IsWindowVisible(toast.hwnd) }, 0);
    }

    fn position(
        point: (i32, i32),
        work: (i32, i32, i32, i32),
        size: (i32, i32),
    ) -> Option<(i32, i32)> {
        place(
            POINT {
                x: point.0,
                y: point.1,
            },
            RECT {
                left: work.0,
                top: work.1,
                right: work.2,
                bottom: work.3,
            },
            SIZE {
                cx: size.0,
                cy: size.1,
            },
            16,
        )
        .map(|p| (p.x, p.y))
    }

    #[test]
    fn prefers_below_and_to_the_right_at_negative_coordinates() {
        assert_eq!(
            position((-800, -400), (-1000, -500, 0, 0), (130, 36)),
            Some((-784, -384))
        );
    }

    #[test]
    fn flips_at_the_work_area_edges_not_the_monitor_edges() {
        assert_eq!(
            position((990, 758), (0, 0, 1000, 760), (130, 36)),
            Some((844, 706))
        );
    }

    #[test]
    fn clamps_for_a_pointer_in_the_taskbar_and_an_overwide_preference() {
        assert_eq!(
            position((15, 790), (0, 0, 140, 760), (135, 36)),
            Some((5, 724))
        );
    }

    #[test]
    fn reduces_the_gap_on_a_monitor_with_little_room() {
        assert_eq!(
            position((45, 45), (0, 0, 100, 100), (50, 50)),
            Some((50, 50))
        );
    }

    #[test]
    fn refuses_empty_areas_and_boxes_that_cannot_avoid_the_pointer() {
        assert_eq!(position((0, 0), (0, 0, 0, 100), (50, 20)), None);
        assert_eq!(position((3, 3), (0, 0, 8, 8), (8, 8)), None);
    }

    #[test]
    fn extreme_screen_coordinates_do_not_overflow() {
        assert_eq!(
            position(
                (i32::MAX, i32::MIN),
                (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
                (10, 10)
            ),
            Some((i32::MAX - 26, i32::MIN + 16)),
        );
    }

    #[test]
    fn label_is_single_line_and_truncates_on_a_unicode_scalar_boundary() {
        assert_eq!(
            String::from_utf16(&label(" 前进\n&后退 ")).unwrap(),
            "前进 &后退"
        );
        let name = "😀".repeat(MAX_NAME_CHARS + 5);
        assert_eq!(
            String::from_utf16(&label(&name)).unwrap(),
            format!("{}…", "😀".repeat(MAX_NAME_CHARS))
        );
    }
}
