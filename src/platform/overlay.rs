use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, UnregisterClassW,
    UpdateLayeredWindow, HTTRANSPARENT, HWND_TOPMOST, MA_NOACTIVATE, SWP_HIDEWINDOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, ULW_ALPHA, WM_CLOSE,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::{config::Trail, gesture::Point};

mod high_refresh;
use high_refresh::Tiles;

// A single 8K UHD frame fits; a very large/sparse multi-monitor desktop cannot
// cause an unbounded DIB allocation. Keep the newest visible path that fits.
const MAX_SIDE: i32 = 16_384;
const MAX_PIXELS: i64 = 32 * 1024 * 1024;
const MAX_POINTS: usize = 4096;
const BORDER_WIDTH: i32 = 3;
const BORDER_BLUE: u32 = 0xFF00_78FF; // AARRGGBB in memory as BGRA on Windows.

/// Owned and dropped on the Win32 message-loop thread. Coordinates and stroke
/// widths are physical pixels, not scaled by the target window's DPI.
pub(super) struct Overlay {
    trail: Layer,
    tiles: Tiles,
    border: [Layer; 4],
    // Fields drop in declaration order: destroy all HWNDs before unregistering.
    class: WindowClass,
}

impl Overlay {
    pub(super) fn new() -> io::Result<Self> {
        // A newly created window inherits the creating thread's DPI context.
        let _dpi = PhysicalDpi::enter()?;
        let class = WindowClass::register()?;
        let trail = Layer::new(&class)?;
        let border = [
            Layer::new(&class)?,
            Layer::new(&class)?,
            Layer::new(&class)?,
            Layer::new(&class)?,
        ];
        Ok(Self {
            trail,
            tiles: Tiles::default(),
            border,
            class,
        })
    }

    pub(super) fn hide(&mut self) {
        self.hide_trail();
        for edge in &mut self.border {
            edge.hide();
        }
    }

    fn hide_trail(&mut self) {
        self.trail.hide();
        self.tiles.reset();
    }

    /// Call after painting. A gesture that exceeded the tile budget uses the
    /// standard renderer and should not be scheduled faster than 60 Hz.
    pub(super) fn high_refresh_interval(&self, display_period: Duration) -> Duration {
        self.tiles.interval(display_period)
    }

    pub(super) fn show_path(&mut self, path: &[Point], opts: &Trail) {
        for edge in &mut self.border {
            edge.hide();
        }
        let alpha = (opts.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        if !opts.enabled || alpha == 0 || !opts.width.is_finite() || opts.width <= 0.0 {
            self.hide_trail();
            return;
        }
        let Ok(_dpi) = PhysicalDpi::enter() else {
            self.hide_trail();
            return;
        };
        let Some(screen) = virtual_screen() else {
            self.hide_trail();
            return;
        };
        let path = &path[path.len().saturating_sub(MAX_POINTS)..];
        let stroke = Stroke::new(opts);
        if opts.high_refresh && !path.is_empty() {
            if self.tiles.show(&self.class, path, stroke, alpha, screen) {
                self.trail.hide();
                // The standard DIB can be much larger than the whole tile budget.
                self.trail.dib = None;
                return;
            }
        } else {
            self.tiles.reset();
        }
        let Some((path, bounds)) = visible_path(path, stroke.reach, screen) else {
            self.trail.hide();
            return;
        };
        self.trail.paint(bounds, alpha, |frame| {
            frame.fill(0);
            match path {
                [point] => stroke.draw(frame, *point, *point, bounds),
                _ => {
                    for pair in path.windows(2) {
                        stroke.draw(frame, pair[0], pair[1], bounds);
                    }
                }
            }
        });
    }

    pub(super) fn show_window(&mut self, rect: RECT) {
        self.hide_trail();
        let Ok(_dpi) = PhysicalDpi::enter() else {
            self.hide();
            return;
        };
        let bounds = Bounds::from(rect);
        let Some(screen) = virtual_screen().filter(|_| bounds.is_nonempty()) else {
            self.hide();
            return;
        };
        // Clip each real edge independently, rather than inventing a new border
        // along the viewport when the window extends offscreen.
        for (layer, edge) in self.border.iter_mut().zip(bounds.border_edges()) {
            if let Some(edge) = edge.intersection(screen) {
                layer.show_solid_edge(edge);
            } else {
                layer.hide();
            }
        }
    }
}

struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    fn enter() -> io::Result<Self> {
        // Keep coordinate-sensitive USER calls unvirtualized without changing
        // the process or the caller's persistent awareness mode.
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

struct WindowClass {
    instance: HINSTANCE,
    name: Vec<u16>,
}

impl WindowClass {
    fn register() -> io::Result<Self> {
        static NEXT_CLASS: AtomicU32 = AtomicU32::new(0);
        let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
        let name: Vec<_> = format!("Huaji.TrailOverlay.{id}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: Null asks for the current executable's module; the UTF-16
        // class name stays alive until after UnregisterClassW.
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
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_CLOSE => 0, // Owned by Layer; the runtime decides when to destroy it.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

struct Layer {
    hwnd: HWND,
    dib: Option<Dib>,
    visible: bool,
    solid_edge: Option<Bounds>,
}

impl Layer {
    fn new(class: &WindowClass) -> io::Result<Self> {
        // WS_EX_TRANSPARENT on a layered window passes input through even where
        // its pixels are opaque, including to windows owned by other threads.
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
            dib: None,
            visible: false,
            solid_edge: None,
        })
    }

    fn hide(&mut self) {
        if self.visible {
            // Unlike a normal show/hide sequence, this never changes activation.
            let ok = unsafe {
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                )
            };
            self.visible = ok == 0;
        }
        self.solid_edge = None;
    }

    fn show_solid_edge(&mut self, bounds: Bounds) {
        if self.solid_edge == Some(bounds) {
            return;
        }
        // Each edge is its own thin layered window; neither clearing the DIB
        // nor uploading pixels touches the rectangle's interior.
        if self.paint(bounds, 255, |frame| frame.fill(BORDER_BLUE)) {
            self.solid_edge = Some(bounds);
        }
    }

    fn paint(&mut self, bounds: Bounds, alpha: u8, render: impl FnOnce(&mut Frame<'_>)) -> bool {
        self.paint_if_changed(bounds, alpha, |frame| {
            render(frame);
            true
        })
    }

    // Returning false is only valid for an already-presented surface at the
    // same bounds and opacity. New or resized DIBs always need an upload.
    fn paint_if_changed(
        &mut self,
        bounds: Bounds,
        alpha: u8,
        render: impl FnOnce(&mut Frame<'_>) -> bool,
    ) -> bool {
        let Some((width, height)) = bounds.frame_size() else {
            self.hide();
            return false;
        };
        let reused = self.dib.as_ref().is_some_and(|dib| dib.fits(width, height));
        if !reused {
            // Drop the old backing store before growing; the compositor owns
            // its own presented copy, so this does not blank the visible HWND.
            self.dib = None;
            self.dib = Dib::new(width, height);
        }
        let Some(dib) = self.dib.as_mut() else {
            self.hide();
            return false;
        };
        if !render(&mut dib.frame(width, height)) && reused && self.visible {
            return true;
        }

        let origin = POINT {
            x: bounds.left,
            y: bounds.top,
        };
        let source = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: The DC holds a selected 32-bit top-down DIB covering `size`.
        // All argument pointers and the DC remain valid for this synchronous call.
        let updated = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &origin,
                &size,
                dib.dc,
                &source,
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        if updated == 0 {
            self.hide();
            return false;
        }
        if !self.visible {
            // Upload before showing; subsequent frames replace content and
            // geometry atomically without toggling visibility.
            self.visible = unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                ) != 0
            };
        }
        self.visible
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.hwnd) };
    }
}

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl Dib {
    fn new(width: i32, height: i32) -> Option<Self> {
        // Quantized capacity avoids reallocating on each additional pixel.
        let (wide, tall) = ((width + 63) & !63, (height + 63) & !63);
        let (width, height) = if fits_limit(i64::from(wide), i64::from(tall)) {
            (wide, tall)
        } else {
            (width, height)
        };
        // SAFETY: Sizes were checked by Layer::paint. A 32-bpp scanline is
        // DWORD-aligned, and negative height selects top-to-bottom row order.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            let bits = bits.cast::<u32>();
            // Initialize the backing store before ever borrowing it as [u32].
            bits.write_bytes(0, width as usize * height as usize);
            Some(Self {
                dc,
                bitmap,
                previous,
                bits,
                width,
                height,
            })
        }
    }

    fn fits(&self, width: i32, height: i32) -> bool {
        self.width >= width && self.height >= height
    }

    fn frame(&mut self, width: i32, height: i32) -> Frame<'_> {
        debug_assert!(self.fits(width, height));
        let stride = self.width as usize;
        // SAFETY: The selected DIB owns this DWORD-aligned storage. No other
        // thread uses the DC and the borrow ends before the next GDI/USER call.
        let pixels = unsafe {
            GdiFlush();
            slice::from_raw_parts_mut(self.bits, stride * height as usize)
        };
        Frame {
            pixels,
            stride,
            width: width as usize,
            height: height as usize,
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
        }
    }
}

struct Frame<'a> {
    pixels: &'a mut [u32],
    stride: usize,
    width: usize,
    height: usize,
}

impl Frame<'_> {
    fn fill(&mut self, pixel: u32) {
        for row in self.pixels.chunks_exact_mut(self.stride) {
            row[..self.width].fill(pixel);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl From<RECT> for Bounds {
    fn from(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

impl Bounds {
    fn is_nonempty(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let bounds = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        bounds.is_nonempty().then_some(bounds)
    }

    fn frame_size(self) -> Option<(i32, i32)> {
        let width = i64::from(self.right) - i64::from(self.left);
        let height = i64::from(self.bottom) - i64::from(self.top);
        fits_limit(width, height).then_some((width as i32, height as i32))
    }

    fn border_edges(self) -> [Self; 4] {
        let inner_top = self.top.saturating_add(BORDER_WIDTH).min(self.bottom);
        let inner_bottom = self.bottom.saturating_sub(BORDER_WIDTH).max(inner_top);
        let inner_left = self.left.saturating_add(BORDER_WIDTH).min(self.right);
        let inner_right = self.right.saturating_sub(BORDER_WIDTH).max(inner_left);
        [
            Self {
                bottom: inner_top,
                ..self
            },
            Self {
                top: inner_bottom,
                ..self
            },
            Self {
                top: inner_top,
                bottom: inner_bottom,
                right: inner_left,
                ..self
            },
            Self {
                top: inner_top,
                bottom: inner_bottom,
                left: inner_right,
                ..self
            },
        ]
    }
}

fn fits_limit(width: i64, height: i64) -> bool {
    let sides = 1..=i64::from(MAX_SIDE);
    sides.contains(&width) && sides.contains(&height) && width * height <= MAX_PIXELS
}

fn virtual_screen() -> Option<Bounds> {
    let mut bounds: Option<Bounds> = None;
    // SAFETY: EnumDisplayMonitors invokes the callback synchronously and
    // supplies a valid RECT for each monitor in virtual-screen coordinates.
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(union_monitor),
            (&mut bounds as *mut Option<Bounds>) as LPARAM,
        )
    };
    if ok == 0 {
        None
    } else {
        bounds
    }
}

unsafe extern "system" fn union_monitor(
    _: HMONITOR,
    _: HDC,
    rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let accumulated = unsafe { &mut *(data as *mut Option<Bounds>) };
    let next = Bounds::from(unsafe { *rect });
    if next.is_nonempty() {
        *accumulated = Some(match *accumulated {
            None => next,
            Some(bounds) => Bounds {
                left: bounds.left.min(next.left),
                top: bounds.top.min(next.top),
                right: bounds.right.max(next.right),
                bottom: bounds.bottom.max(next.bottom),
            },
        });
    }
    1
}

fn visible_path(path: &[Point], padding: f64, screen: Bounds) -> Option<(&[Point], Bounds)> {
    let last = path.last()?;
    let (mut left, mut top) = (f64::from(last.x), f64::from(last.y));
    let (mut right, mut bottom) = (left, top);
    let mut visible = None;
    for (index, point) in path.iter().enumerate().rev() {
        if !point.x.is_finite() || !point.y.is_finite() {
            break;
        }
        let (x, y) = (f64::from(point.x), f64::from(point.y));
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
        let bounds = Bounds {
            left: (left - padding).floor() as i32,
            top: (top - padding).floor() as i32,
            right: (right + padding).ceil() as i32,
            bottom: (bottom + padding).ceil() as i32,
        };
        if let Some(bounds) = bounds.intersection(screen) {
            if bounds.frame_size().is_none() {
                break;
            }
            visible = Some((&path[index..], bounds));
        }
    }
    visible
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Stroke {
    color: [u8; 3],
    radius: f64,
    reach: f64,
    shadow: bool,
}

impl Stroke {
    fn new(opts: &Trail) -> Self {
        let radius = f64::from(opts.width.min(64.0)) * 0.5;
        Self {
            color: opts.color,
            radius,
            reach: radius + if opts.shadow { 3.0 } else { 0.5 },
            shadow: opts.shadow,
        }
    }

    fn draw(&self, frame: &mut Frame<'_>, a: Point, b: Point, bounds: Bounds) {
        self.draw_capsule::<false>(frame, a, b, bounds);
    }

    fn draw_capsule<const TRACK_CHANGES: bool>(
        &self,
        frame: &mut Frame<'_>,
        mut a: Point,
        mut b: Point,
        bounds: Bounds,
    ) -> bool {
        let mut changed = false;
        if a.y > b.y {
            std::mem::swap(&mut a, &mut b);
        }
        let ax = f64::from(a.x) - f64::from(bounds.left);
        let ay = f64::from(a.y) - f64::from(bounds.top);
        let dx = f64::from(b.x) - f64::from(a.x);
        let dy = f64::from(b.y) - f64::from(a.y);
        let length_sq = dx * dx + dy * dy;
        let first_row = ((ay - self.reach).floor() as usize).min(frame.height);
        let end_row = ((ay + dy + self.reach).ceil() as usize).min(frame.height);
        let reach_sq = self.reach * self.reach;
        let inner = (self.radius - 0.5).max(0.0);
        let inner_sq = inner * inner;
        let solid = self.pixel(0.0);

        // Only scan a narrow span around the capsule on each row. Taking the
        // whole segment bounding box would be quadratic for long diagonals.
        for y in first_row..end_row {
            let py = y as f64 + 0.5 - ay;
            let (t0, t1) = if dy > 0.0 {
                (
                    ((py - self.reach) / dy).clamp(0.0, 1.0),
                    ((py + self.reach) / dy).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 1.0)
            };
            let x0 = ax + t0 * dx;
            let x1 = ax + t1 * dx;
            let first_col = ((x0.min(x1) - self.reach).floor() as usize).min(frame.width);
            let end_col = ((x0.max(x1) + self.reach).ceil() as usize).min(frame.width);
            let row_start = y * frame.stride;
            let row = &mut frame.pixels[row_start + first_col..row_start + end_col];
            for (offset, pixel) in row.iter_mut().enumerate() {
                let px = (first_col + offset) as f64 + 0.5 - ax;
                // Clamped projection gives circular caps and a dot for duplicate points.
                let t = if length_sq > 0.0 {
                    ((px * dx + py * dy) / length_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let rx = px - t * dx;
                let ry = py - t * dy;
                let distance_sq = rx * rx + ry * ry;
                if distance_sq < reach_sq {
                    let sample = if distance_sq <= inner_sq {
                        solid
                    } else {
                        self.pixel(distance_sq.sqrt())
                    };
                    // Each component increases with coverage, so packed max is
                    // the union of the capsules (no darkening at joins/overlap).
                    if TRACK_CHANGES {
                        if sample > *pixel {
                            *pixel = sample;
                            changed = true;
                        }
                    } else {
                        *pixel = (*pixel).max(sample);
                    }
                }
            }
        }
        changed
    }

    fn pixel(&self, distance: f64) -> u32 {
        let fill = (self.radius + 0.5 - distance).clamp(0.0, 1.0);
        let shadow = if self.shadow {
            ((self.reach - distance) / 3.5).clamp(0.0, 1.0) * 0.4
        } else {
            0.0
        };
        // Composite the stroke over the soft black halo, both premultiplied.
        let alpha = ((fill + shadow * (1.0 - fill)) * 255.0).round() as u32;
        let [r, g, b] = self.color.map(|c| (f64::from(c) * fill).round() as u32);
        (alpha << 24) | (r << 16) | (g << 8) | b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_path_keeps_recent_samples_in_negative_screen_space() {
        let path = [
            Point::new(7_000.0, 4_000.0),
            Point::new(-9_000.0, -3_000.0),
            Point::new(-9_100.0, -3_100.0),
        ];
        let screen = Bounds {
            left: -10_000,
            top: -4_000,
            right: 8_000,
            bottom: 5_000,
        };
        let (visible, bounds) = visible_path(&path, 3.0, screen).unwrap();
        assert_eq!(visible, &path[1..]);
        assert_eq!(bounds.frame_size(), Some((106, 106)));
    }

    #[test]
    fn stroke_is_premultiplied_and_overlaps_do_not_accumulate() {
        let opts = Trail {
            enabled: true,
            color: [200, 150, 100],
            width: 4.0,
            opacity: 0.6,
            shadow: true,
            ..Trail::default()
        };
        let stroke = Stroke::new(&opts);
        let bounds = Bounds {
            left: -12,
            top: -12,
            right: 0,
            bottom: 0,
        };
        let a = Point::new(-9.5, -9.5);
        let b = Point::new(-2.5, -2.5);
        let mut pixels = [0u32; 12 * 12];
        let mut frame = Frame {
            pixels: &mut pixels,
            stride: 12,
            width: 12,
            height: 12,
        };
        stroke.draw(&mut frame, a, b, bounds);
        let once = frame.pixels.to_vec();
        stroke.draw(&mut frame, b, a, bounds);
        assert_eq!(&*frame.pixels, once.as_slice());
        assert_eq!(frame.pixels[2 * 12 + 2], 0xFFC8_9664);
        assert_eq!(frame.pixels[9 * 12 + 9], 0xFFC8_9664);
        assert!(frame
            .pixels
            .iter()
            .any(|&pixel| pixel != 0 && pixel >> 24 < 255));
        for &pixel in frame.pixels.iter() {
            let [blue, green, red, alpha] = pixel.to_le_bytes();
            assert!(blue <= alpha && green <= alpha && red <= alpha);
        }
    }

    #[test]
    fn border_clipping_does_not_draw_a_new_edge_at_monitor_boundary() {
        let bounds = Bounds {
            left: -20,
            top: 2,
            right: 20,
            bottom: 12,
        };
        let screen = Bounds {
            left: 0,
            top: 0,
            right: 30,
            bottom: 30,
        };
        let [top, bottom, left, right] = bounds.border_edges();
        assert_eq!(
            top.intersection(screen).unwrap().frame_size(),
            Some((20, 3))
        );
        assert_eq!(
            bottom.intersection(screen).unwrap().frame_size(),
            Some((20, 3))
        );
        assert!(left.intersection(screen).is_none());
        assert_eq!(
            right.intersection(screen).unwrap().frame_size(),
            Some((3, 4))
        );
    }
}
