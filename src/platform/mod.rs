mod frame_clock;
mod overlay;
mod toast;

use self::{
    frame_clock::{paint_budget, DisplayClock, PaintTimer, Wake as TimerWake, STANDARD_INTERVAL},
    overlay::Overlay,
    toast::Toast,
};
use crate::{
    config::{same_app_path, Config, ExcludedApp},
    gesture::{self, Point},
    shortcut::{self, Shortcut},
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{OsStr, OsString},
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
        RECT, WPARAM,
    },
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{
            CreateMutexW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
            QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
    UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

const TRAY_CLASS: &str = "Huaji.Controller.35E9F5";
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_SETTINGS: u32 = WM_APP + 2;
const WM_STOP: u32 = WM_APP + 3;
const WM_TRAIL_WAKE: u32 = WM_APP + 4;
const TIMER: usize = 1;
const MAX_POINTS: usize = 768;
const MAX_CAPTURE: Duration = Duration::from_secs(12);
const NAME_DURATION: Duration = Duration::from_millis(900);
const ICON_ID: u16 = 101;
static TRAY_EXIT: AtomicBool = AtomicBool::new(false);
pub fn exit_requested() -> bool {
    TRAY_EXIT.load(Ordering::Acquire)
}

type Wake = Arc<Mutex<Option<eframe::egui::Context>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickPurpose {
    Exclusion,
    Profile,
}

pub enum Event {
    Picked(PickPurpose, ExcludedApp),
    Status(String),
    PickCancelled(PickPurpose),
}

enum Command {
    Update(Config),
    Pick(PickPurpose),
    CancelPick,
    MainWindow(usize),
}

#[derive(Clone)]
pub struct Control {
    tx: mpsc::Sender<Command>,
    rx: Arc<Mutex<mpsc::Receiver<Event>>>,
    wake: Wake,
}

impl Control {
    pub fn update(&self, config: Config) {
        let _ = self.tx.send(Command::Update(config));
    }
    pub fn pick_window(&self, purpose: PickPurpose) {
        let _ = self.tx.send(Command::Pick(purpose));
    }
    pub fn cancel_pick(&self) {
        let _ = self.tx.send(Command::CancelPick);
    }
    pub fn drain(&self) -> Vec<Event> {
        self.rx
            .lock()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default()
    }
    pub fn attach(&self, hwnd: HWND, ctx: eframe::egui::Context) {
        if let Ok(mut current) = self.wake.lock() {
            *current = Some(ctx);
        }
        let _ = self.tx.send(Command::MainWindow(hwnd as usize));
    }
}

pub struct SingleInstance(HANDLE);
impl SingleInstance {
    pub fn acquire(show_existing: bool) -> io::Result<Option<Self>> {
        let name = wide("Local\\Huaji.35E9F5");
        unsafe {
            let h = CreateMutexW(null(), 0, name.as_ptr());
            let last_error = GetLastError();
            if h.is_null() {
                return Err(io::Error::from_raw_os_error(last_error as i32));
            }
            if last_error == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                if !show_existing {
                    return Ok(None);
                }
                let cls = wide(TRAY_CLASS);
                let hwnd = FindWindowW(cls.as_ptr(), null());
                if !hwnd.is_null() {
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    if pid != 0 {
                        AllowSetForegroundWindow(pid);
                    }
                    PostMessageW(hwnd, WM_SHOW_SETTINGS, 0, 0);
                }
                return Ok(None);
            }
            Ok(Some(Self(h)))
        }
    }
}
impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct Runtime {
    hwnd: usize,
    worker: Option<JoinHandle<()>>,
    show_requests: mpsc::Receiver<()>,
}
impl Runtime {
    pub fn start(config: Config) -> Result<(Self, Control, bool), String> {
        let (to_runtime, commands) = mpsc::channel();
        let (events, from_runtime) = mpsc::channel();
        let (ready, initialized) = mpsc::sync_channel(1);
        let (request_settings, show_requests) = mpsc::sync_channel(1);
        let wake = Arc::new(Mutex::new(None));
        let worker_wake = wake.clone();
        let worker = thread::Builder::new()
            .name("huaji-win32".into())
            .spawn(move || {
                // All HWNDs, the mouse hook and mutable capture state live on this thread.
                unsafe {
                    run(
                        config,
                        commands,
                        events,
                        worker_wake,
                        ready,
                        request_settings,
                    );
                }
            })
            .map_err(|e| e.to_string())?;
        match initialized.recv() {
            Ok(Ok((hwnd, tray))) => Ok((
                Self {
                    hwnd,
                    worker: Some(worker),
                    show_requests,
                },
                Control {
                    tx: to_runtime,
                    rx: Arc::new(Mutex::new(from_runtime)),
                    wake,
                },
                tray,
            )),
            result => {
                let _ = worker.join();
                Err(result
                    .ok()
                    .and_then(Result::err)
                    .unwrap_or_else(|| "手势线程未能启动".into()))
            }
        }
    }

    /// Start at login without constructing a GUI window; a tray click or a manual
    /// second launch requests settings, and tray Exit closes the request channel.
    pub fn wait_for_settings(&self) -> bool {
        self.show_requests.recv().is_ok() && !exit_requested()
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_STOP, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Target {
    root: HWND,
    pid: u32,
}
impl Target {
    fn from_window(hwnd: HWND) -> Option<Self> {
        if hwnd.is_null() {
            return None;
        }
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root.is_null() {
            return None;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(root, &mut pid);
        }
        (pid != 0).then_some(Self { root, pid })
    }
    fn under(p: POINT) -> Option<Self> {
        Self::from_window(unsafe { WindowFromPoint(p) })
    }
    fn foreground() -> Option<Self> {
        Self::from_window(unsafe { GetForegroundWindow() })
    }
    fn matches(self, other: Self) -> bool {
        self.root == other.root && self.pid == other.pid
    }
}

struct Stroke {
    target: Target,
    points: Vec<Point>,
    started: Instant,
    trigger_px: f32,
    bounds: (Point, Point),
    moved: bool,
    cancelled: bool,
}
impl Stroke {
    fn new(target: Target, p: POINT) -> Self {
        let scale = unsafe { GetDpiForWindow(target.root) }.max(96) as f32 / 96.0;
        let first = point(p);
        let mut points = Vec::with_capacity(128);
        points.push(first);
        Self {
            target,
            points,
            started: Instant::now(),
            trigger_px: gesture::MIN_RAW_SPAN * scale,
            bounds: (first, first),
            moved: false,
            cancelled: false,
        }
    }
    fn extend(&mut self, p: POINT) -> bool {
        if self.cancelled {
            return false;
        }
        if self.started.elapsed() >= MAX_CAPTURE {
            self.cancelled = true;
            return true;
        }
        let next = point(p);
        let last = self.points[self.points.len() - 1];
        if next == last {
            return false;
        }
        // Use the same span concept as the recognizer. On a foldback the pointer
        // can cross the start and come back, but the longest side still counts.
        let (min, max) = &mut self.bounds;
        min.x = min.x.min(next.x);
        min.y = min.y.min(next.y);
        max.x = max.x.max(next.x);
        max.y = max.y.max(next.y);
        self.moved |= (max.x - min.x).max(max.y - min.y) >= self.trigger_px;
        if self.points.len() == MAX_POINTS {
            // Keep both the start and the latest movement on very dense input devices.
            let mut out = 1;
            for i in (2..self.points.len()).step_by(2) {
                self.points[out] = self.points[i];
                out += 1;
            }
            self.points.truncate(out);
        }
        self.points.push(next);
        true
    }
}

struct ProcessPolicy {
    at: Instant,
    can_inject: bool,
    path: Option<PathBuf>,
}
struct HookState {
    own_pid: u32,
    integrity: Option<u32>,
    config: Config,
    processes: HashMap<u32, ProcessPolicy>,
    stroke: Option<Stroke>,
    completed: Option<Stroke>,
    changed: bool,
    picking: Option<(PickPurpose, Instant)>,
    selected: Option<(PickPurpose, Instant, Target)>,
    suppress_left_up: bool,
}
impl HookState {
    fn mouse(&mut self, message: u32, p: POINT) -> bool {
        if message == WM_LBUTTONUP && self.suppress_left_up {
            self.suppress_left_up = false;
            return true;
        }
        if let (WM_LBUTTONDOWN, Some((purpose, started))) = (message, self.picking) {
            // Snapshot the clicked window, rather than hit-testing a second time
            // after the user has moved or a different window has opened.
            let Some(target) = pick_target(p) else {
                return false;
            };
            self.selected = Some((purpose, started, target));
            self.picking = None;
            self.suppress_left_up = true;
            return true;
        }
        match message {
            WM_RBUTTONDOWN if self.stroke.is_some() => true,
            WM_RBUTTONDOWN
                if self.config.enabled && self.picking.is_none() && self.selected.is_none() =>
            {
                let Some(target) = Target::under(p) else {
                    return false;
                };
                if target.pid == self.own_pid || is_shell_surface(target.root) {
                    return false;
                }
                // Leave normal right-clicks alone where UIPI could block their replay.
                if !self.accepts_input(target.pid) {
                    return false;
                }
                if let Some(foreground) = Target::foreground() {
                    if foreground.pid != target.pid && !self.accepts_input(foreground.pid) {
                        return false;
                    }
                }
                self.stroke = Some(Stroke::new(target, p));
                true
            }
            WM_MOUSEMOVE => {
                if let Some(stroke) = &mut self.stroke {
                    self.changed |= stroke.extend(p);
                }
                false
            }
            WM_RBUTTONUP => {
                if let Some(mut stroke) = self.stroke.take() {
                    stroke.extend(p);
                    self.completed = Some(stroke);
                    self.changed = true;
                    true
                } else {
                    false
                }
            }
            WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                if let Some(stroke) = &mut self.stroke {
                    stroke.cancelled = true;
                    self.changed = true;
                }
                false
            }
            _ => false,
        }
    }

    fn accepts_input(&mut self, pid: u32) -> bool {
        if self.processes.len() >= 64 {
            self.processes.clear();
        }
        let needs_path = !self.config.excluded.is_empty() || !self.config.app_profiles.is_empty();
        let entry = self
            .processes
            .entry(pid)
            .or_insert_with(|| process_policy(pid, self.integrity, needs_path));
        if entry.at.elapsed() > Duration::from_secs(2) {
            *entry = process_policy(pid, self.integrity, needs_path);
        }
        entry.can_inject
            && (!needs_path
                || entry
                    .path
                    .as_ref()
                    .is_some_and(|path| !is_excluded(&self.config, path)))
    }
}

thread_local! {
    static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) };
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    static MAIN_WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
    static PAINT_WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
    // One outstanding paint request, either a queued window message or a timer.
    static PAINT_PENDING: Cell<bool> = const { Cell::new(false) };
    static REQUEST_SETTINGS: RefCell<Option<mpsc::SyncSender<()>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam != 0 {
        let mouse = &*(lparam as *const MSLLHOOKSTRUCT);
        if mouse.flags & LLMHF_INJECTED == 0 {
            let swallow = HOOK.with(|state| {
                state
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut value| {
                        value.as_mut().map(|s| {
                            let swallow = s.mouse(wparam as u32, mouse.pt);
                            if s.config.trail.high_refresh
                                && s.config.trail.enabled
                                && s.config.trail.opacity > 0.0
                                && s.changed
                                && (s.stroke.as_ref().is_some_and(|t| t.moved)
                                    || s.completed.as_ref().is_some_and(|t| t.moved))
                            {
                                let urgent = wparam as u32 != WM_MOUSEMOVE
                                    && (s.completed.is_some()
                                        || s.stroke.as_ref().is_some_and(|t| t.cancelled));
                                request_fast_paint(urgent);
                            }
                            swallow
                        })
                    })
                    .unwrap_or(false)
            });
            if swallow {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

fn request_fast_paint(urgent: bool) {
    let hwnd = PAINT_WINDOW.with(Cell::get);
    if !hwnd.is_null()
        && (urgent || !PAINT_PENDING.with(Cell::get))
        && unsafe { PostMessageW(hwnd, WM_TRAIL_WAKE, 0, 0) } != 0
    {
        PAINT_PENDING.with(|pending| pending.set(true));
    }
}

struct Notify {
    tx: mpsc::Sender<Event>,
    wake: Wake,
}
impl Notify {
    fn send(&self, event: Event) {
        // Login mode can run indefinitely without opening UI. Do not queue
        // gesture results until there is a settings window to display them.
        if let Some(ctx) = self.wake.lock().ok().and_then(|ctx| ctx.clone()) {
            if self.tx.send(event).is_ok() {
                ctx.request_repaint();
            }
        }
    }
    fn status(&self, text: impl Into<String>) {
        self.send(Event::Status(text.into()));
    }
}

unsafe fn run(
    config: Config,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    wake: Wake,
    ready: mpsc::SyncSender<Result<(usize, bool), String>>,
    request_settings: mpsc::SyncSender<()>,
) {
    let fail = |name: &str| {
        let _ = ready.send(Err(format!("{name}：{}", io::Error::last_os_error())));
    };
    let hinst = GetModuleHandleW(null());
    let class = wide(TRAY_CLASS);
    let wndclass = WNDCLASSW {
        lpfnWndProc: Some(controller_proc),
        hInstance: hinst,
        lpszClassName: class.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&wndclass) == 0 {
        fail("无法注册手势窗口");
        return;
    }
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class.as_ptr(),
        class.as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        hinst,
        null(),
    );
    if hwnd.is_null() {
        fail("无法创建手势窗口");
        return;
    }
    let mut overlay = match Overlay::new() {
        Ok(overlay) => overlay,
        Err(e) => {
            let _ = ready.send(Err(format!("无法创建轨迹覆盖层：{e}")));
            DestroyWindow(hwnd);
            return;
        }
    };
    // The name hint is optional: failure to create it cannot disable gestures.
    let mut toast = NameToast {
        window: Toast::new().ok(),
        hide_at: None,
    };
    let mut display = TrailDisplay::new(hwnd);
    if SetTimer(hwnd, TIMER, STANDARD_INTERVAL.as_millis() as u32, None) == 0 {
        fail("无法启动手势计时器");
        DestroyWindow(hwnd);
        return;
    }
    HOOK.with(|state| {
        *state.borrow_mut() = Some(HookState {
            own_pid: GetCurrentProcessId(),
            integrity: process_integrity(GetCurrentProcess()),
            config,
            processes: HashMap::new(),
            stroke: None,
            completed: None,
            changed: false,
            picking: None,
            selected: None,
            suppress_left_up: false,
        })
    });
    let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0);
    if hook.is_null() {
        fail("无法安装鼠标钩子");
        DestroyWindow(hwnd);
        return;
    }
    let tray = Tray::new(hwnd, hinst);
    let has_tray = tray.active;
    TRAY.with(|state| *state.borrow_mut() = Some(tray));
    REQUEST_SETTINGS.with(|sender| *sender.borrow_mut() = Some(request_settings));
    let notify = Notify { tx: events, wake };
    if ready.send(Ok((hwnd as usize, has_tray))).is_ok() {
        let mut msg: MSG = zeroed();
        let mut highlight: Option<(i32, i32, i32, i32)> = None;
        let mut currently_picking = false;
        loop {
            if let Some(timer) = display.timer.as_ref().filter(|_| display.armed) {
                match timer.wait() {
                    TimerWake::Due => {
                        display.armed = false;
                        PAINT_PENDING.with(|pending| pending.set(false));
                        pump(
                            &commands,
                            &notify,
                            &mut overlay,
                            &mut display,
                            &mut toast,
                            &mut highlight,
                            &mut currently_picking,
                        );
                        continue;
                    }
                    TimerWake::Message => {
                        if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                            continue;
                        }
                        if msg.message == WM_QUIT {
                            break;
                        }
                    }
                    TimerWake::Error => {
                        display.disable();
                        continue;
                    }
                }
            } else if GetMessageW(&mut msg, null_mut(), 0, 0) <= 0 {
                break;
            }
            if msg.hwnd == hwnd && matches!(msg.message, WM_TIMER | WM_TRAIL_WAKE) {
                if msg.message == WM_TRAIL_WAKE && !display.armed {
                    PAINT_PENDING.with(|pending| pending.set(false));
                }
                pump(
                    &commands,
                    &notify,
                    &mut overlay,
                    &mut display,
                    &mut toast,
                    &mut highlight,
                    &mut currently_picking,
                );
            } else {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    UnhookWindowsHookEx(hook);
    REQUEST_SETTINGS.with(|sender| drop(sender.borrow_mut().take()));
    TRAY.with(|state| drop(state.borrow_mut().take()));
    KillTimer(hwnd, TIMER);
    DestroyWindow(hwnd);
    UnregisterClassW(class.as_ptr(), hinst);
}

struct TrailDisplay {
    timer: Option<PaintTimer>,
    armed: bool,
    clock: DisplayClock,
    deadline: Option<Instant>,
}
impl TrailDisplay {
    fn new(hwnd: HWND) -> Self {
        let timer = PaintTimer::new();
        if timer.is_some() {
            PAINT_WINDOW.with(|window| window.set(hwnd));
        }
        Self {
            timer,
            armed: false,
            clock: DisplayClock::default(),
            deadline: None,
        }
    }

    fn stop(&mut self) {
        if self.armed {
            if let Some(timer) = &self.timer {
                timer.cancel();
            }
            self.armed = false;
        }
        if self.deadline.take().is_some() {
            self.clock.invalidate();
        }
        PAINT_PENDING.with(|pending| pending.set(false));
    }

    fn disable(&mut self) {
        self.stop();
        self.timer = None;
        PAINT_WINDOW.with(|window| window.set(null_mut()));
    }

    /// Keep the dirty state until the next frame, unless pacing isn't available.
    fn defer(&mut self) -> bool {
        let Some(timer) = &self.timer else {
            return false;
        };
        let Some(delay) = self
            .deadline
            .and_then(|due| due.checked_duration_since(Instant::now()))
        else {
            if self.armed {
                timer.cancel();
                self.armed = false;
                PAINT_PENDING.with(|pending| pending.set(false));
            }
            return false;
        };
        if !self.armed {
            if !timer.arm(delay) {
                self.disable();
                return false;
            }
            self.armed = true;
            PAINT_PENDING.with(|pending| pending.set(true));
        }
        true
    }
}

struct NameToast {
    window: Option<Toast>,
    hide_at: Option<Instant>,
}
impl NameToast {
    fn show(&mut self, point: POINT, name: &str) {
        if let Some(window) = &mut self.window {
            window.show(point, name);
            self.hide_at = Some(Instant::now() + NAME_DURATION);
        }
    }

    fn tick(&mut self, hide_now: bool) {
        if self
            .hide_at
            .is_some_and(|deadline| hide_now || Instant::now() >= deadline)
        {
            if let Some(window) = &mut self.window {
                window.hide();
            }
            self.hide_at = None;
        }
    }
}

fn pump(
    commands: &mpsc::Receiver<Command>,
    notify: &Notify,
    overlay: &mut Overlay,
    display: &mut TrailDisplay,
    toast: &mut NameToast,
    highlight: &mut Option<(i32, i32, i32, i32)>,
    currently_picking: &mut bool,
) {
    // Pull snapshots out of the callback's state before doing rendering, recognition or input injection.
    let (picking, selected, finished, path, trail, redraw, show_name, capturing) =
        HOOK.with(|state| {
            let mut state = state.borrow_mut();
            let s = state
                .as_mut()
                .expect("hook state is initialized before the timer");
            for command in commands.try_iter() {
                match command {
                    Command::Update(cfg) => {
                        if !cfg.enabled && s.config.enabled {
                            if let Some(stroke) = &mut s.stroke {
                                if stroke.moved {
                                    stroke.cancelled = true;
                                }
                            }
                            if let Some(stroke) = &mut s.completed {
                                if stroke.moved {
                                    stroke.cancelled = true;
                                }
                            }
                        }
                        s.config = cfg;
                        s.processes.clear();
                        s.changed = true;
                    }
                    Command::Pick(purpose) => {
                        s.picking = Some((purpose, Instant::now()));
                        s.selected = None;
                        if let Some(stroke) = &mut s.stroke {
                            stroke.cancelled = true;
                        }
                        s.completed = None;
                        s.changed = true;
                    }
                    Command::CancelPick => {
                        s.picking = None;
                        s.selected = None;
                        s.changed = true;
                    }
                    Command::MainWindow(hwnd) => MAIN_WINDOW.with(|h| h.set(hwnd as HWND)),
                }
            }
            if let Some((purpose, started)) = s.picking {
                if unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } < 0
                    || started.elapsed() >= Duration::from_secs(30)
                {
                    s.picking = None;
                    notify.send(Event::PickCancelled(purpose));
                }
            }
            if let Some(stroke) = &mut s.stroke {
                if !stroke.cancelled && stroke.started.elapsed() >= MAX_CAPTURE {
                    stroke.cancelled = true;
                    s.changed = true;
                }
            }
            let has_visible_path = s.config.trail.enabled
                && s.config.trail.opacity > 0.0
                && s.picking.is_none()
                && s.stroke.as_ref().is_some_and(|t| t.moved && !t.cancelled);
            let high = has_visible_path && s.config.trail.high_refresh && display.timer.is_some();
            if !high {
                display.stop();
            }
            let redraw = if high && s.changed && display.defer() {
                false
            } else {
                std::mem::take(&mut s.changed)
            };
            let path = if redraw && has_visible_path {
                s.stroke
                    .as_ref()
                    .filter(|t| t.moved && !t.cancelled)
                    .map(|t| t.points.clone())
            } else {
                None
            };
            (
                s.picking.is_some(),
                s.selected.take(),
                s.completed.take(),
                path,
                s.config.trail.clone(),
                redraw,
                s.config.enabled && s.config.show_gesture_name,
                s.stroke.is_some(),
            )
        });
    toast.tick(!show_name || picking || capturing);

    if picking {
        let mut cursor: POINT = unsafe { zeroed() };
        let rect = if unsafe { GetCursorPos(&mut cursor) } != 0 {
            pick_target(cursor).and_then(|t| window_bounds(t.root))
        } else {
            None
        };
        let next = rect.map(|r| (r.left, r.top, r.right, r.bottom));
        if !*currently_picking || next != *highlight {
            match rect {
                Some(rect) => overlay.show_window(rect),
                None => overlay.hide(),
            }
            *highlight = next;
        }
    } else if let Some(path) = path {
        let mut trail = trail;
        trail.high_refresh &= display.timer.is_some();
        if trail.high_refresh {
            let period = display
                .clock
                .period(*path.last().expect("visible path has points"));
            let start = Instant::now();
            overlay.show_path(&path, &trail);
            display.deadline =
                Some(start + paint_budget(overlay.high_refresh_interval(period), start.elapsed()));
        } else {
            overlay.show_path(&path, &trail);
        }
    } else if redraw || *currently_picking {
        overlay.hide();
        *highlight = None;
    }
    *currently_picking = picking;

    if let Some((purpose, started, target)) = selected {
        let app = Target::from_window(target.root)
            .filter(|live| live.matches(target))
            .and_then(|live| process_path(live.pid));
        match app {
            Some(path) => notify.send(Event::Picked(purpose, ExcludedApp { path })),
            None => {
                HOOK.with(|state| {
                    if let Some(s) = state.borrow_mut().as_mut() {
                        s.picking = Some((purpose, started));
                    }
                });
                notify.status("未能读取所选应用。请另选一个应用窗口，或按 Esc 取消。");
            }
        }
    }
    if let Some(stroke) = finished {
        if let Some((point, name)) = finish(stroke, notify) {
            toast.show(point, &name);
        }
    }
}

fn is_excluded(config: &Config, path: &Path) -> bool {
    config
        .excluded
        .iter()
        .any(|app| same_app_path(&app.path, path))
}

fn resolve_gesture<'a>(
    config: &'a Config,
    points: &[Point],
    path: Option<&Path>,
) -> Option<(&'a str, Option<&'a str>)> {
    if !config.enabled
        || path.is_some_and(|path| is_excluded(config, path))
        || (path.is_none() && (!config.excluded.is_empty() || !config.app_profiles.is_empty()))
    {
        return None;
    }
    config.match_gesture_for(points, path)
}

// Return the caption only after the configured key combination has been sent.
fn finish(stroke: Stroke, notify: &Notify) -> Option<(POINT, String)> {
    if stroke.cancelled {
        return None;
    }
    if !stroke.moved {
        let mut cursor: POINT = unsafe { zeroed() };
        if unsafe { GetCursorPos(&mut cursor) } != 0
            && Target::under(cursor).is_some_and(|t| t.matches(stroke.target))
        {
            send_click();
        }
        return None;
    }
    let needs_path = HOOK.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_some_and(|s| !s.config.app_profiles.is_empty() || !s.config.excluded.is_empty())
    });
    let path = if needs_path {
        if !Target::foreground().is_some_and(|t| t.matches(stroke.target)) {
            notify.status("手势未执行：请先激活手势起点所在的窗口。");
            return None;
        }
        // Never use a generic binding if the window's identity could not be verified.
        let Some(path) = process_path(stroke.target.pid) else {
            notify.status("手势未执行：无法验证目标应用。");
            return None;
        };
        Some(path)
    } else {
        None
    };
    let result = HOOK.with(|state| {
        let state = state.borrow();
        let config = &state.as_ref()?.config;
        resolve_gesture(config, &stroke.points, path.as_deref()).map(|(name, key)| {
            (
                name.to_owned(),
                key.map(str::to_owned),
                config.show_gesture_name,
            )
        })
    });
    match result {
        Some((name, Some(key), show_name)) => {
            if !Target::foreground().is_some_and(|t| t.matches(stroke.target)) {
                notify.status("手势未执行：请先激活手势起点所在的窗口。");
                return None;
            }
            match shortcut::parse(&key).and_then(|keys| send_shortcut(&keys)) {
                Ok(()) => {
                    notify.status(format!("{name} · {key}"));
                    if show_name {
                        let p = stroke.points.last()?;
                        return Some((
                            POINT {
                                x: p.x as i32,
                                y: p.y as i32,
                            },
                            name,
                        ));
                    }
                }
                Err(e) => notify.status(format!("{name}未执行：{e}")),
            }
        }
        Some((name, None, _)) => notify.status(format!("{name} · 尚未绑定快捷键")),
        None => notify.status("未识别手势。试着画得大一些，或换一个更容易区分的路径。"),
    }
    None
}

fn send_shortcut(s: &Shortcut) -> Result<(), String> {
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, s.key]
        .iter()
        .any(|&key| unsafe { GetAsyncKeyState(key as i32) } < 0)
    {
        return Err("请先松开键盘上的修饰键和目标键".into());
    }
    let keys: Vec<_> = s
        .modifiers
        .iter()
        .copied()
        .chain(std::iter::once(s.key))
        .collect();
    let mut events: Vec<_> = keys.iter().map(|&v| key_input(v, false)).collect();
    events.extend(keys.iter().rev().map(|&v| key_input(v, true)));
    let n = unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    } as usize;
    if n == events.len() {
        return Ok(());
    }
    let pressed = if n <= keys.len() {
        &keys[..n]
    } else {
        &keys[..(events.len() - n)]
    };
    if !pressed.is_empty() {
        let releases: Vec<_> = pressed.iter().rev().map(|&v| key_input(v, true)).collect();
        unsafe {
            SendInput(
                releases.len() as u32,
                releases.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }
    Err("系统拒绝或未完整发送快捷键（管理员窗口或受保护应用可能限制模拟输入）".into())
}

fn key_input(vk: u16, up: bool) -> INPUT {
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if shortcut::is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
fn send_click() {
    let mouse = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let events = [mouse(MOUSEEVENTF_RIGHTDOWN), mouse(MOUSEEVENTF_RIGHTUP)];
    unsafe {
        if SendInput(2, events.as_ptr(), size_of::<INPUT>() as i32) == 1 {
            SendInput(1, events[1..].as_ptr(), size_of::<INPUT>() as i32);
        }
    }
}

fn process_integrity(process: HANDLE) -> Option<u32> {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        // A mandatory-label SID is small; this pointer-aligned buffer also holds its SID data.
        let mut label = [0_usize; 32];
        let mut returned = 0;
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            label.as_mut_ptr().cast(),
            size_of::<[usize; 32]>() as u32,
            &mut returned,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        (count > 0).then(|| *GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}
fn process_policy(pid: u32, integrity: Option<u32>, query_path: bool) -> ProcessPolicy {
    let at = Instant::now();
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return ProcessPolicy {
            at,
            can_inject: false,
            path: None,
        };
    }
    let can_inject = process_integrity(process)
        .zip(integrity)
        .is_some_and(|(remote, own)| remote <= own);
    let path = if can_inject && query_path {
        image_path(process)
    } else {
        None
    };
    unsafe {
        CloseHandle(process);
    }
    ProcessPolicy {
        at,
        can_inject,
        path,
    }
}
fn process_path(pid: u32) -> Option<PathBuf> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let path = image_path(process);
    unsafe {
        CloseHandle(process);
    }
    path
}
fn image_path(process: HANDLE) -> Option<PathBuf> {
    let mut path = vec![0_u16; 1024];
    let query = |buffer: &mut [u16]| {
        let mut len = buffer.len() as u32;
        let ok =
            unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) } != 0;
        ok.then_some(len as usize)
    };
    let mut len = query(&mut path);
    if len.is_none()
        && unsafe { GetLastError() } == windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER
    {
        path.resize(32768, 0);
        len = query(&mut path);
    }
    let path = PathBuf::from(OsString::from_wide(path.get(..len?)?));
    // The configuration is UTF-8 JSON. Avoid adding a path it cannot persist.
    path.to_str()?;
    Some(path)
}
fn pick_target(p: POINT) -> Option<Target> {
    let target = Target::under(p)?;
    if target.pid == unsafe { GetCurrentProcessId() } || is_shell_surface(target.root) {
        return None;
    }
    Some(target)
}
fn is_shell_surface(hwnd: HWND) -> bool {
    unsafe {
        if hwnd == GetDesktopWindow() || hwnd == GetShellWindow() {
            return true;
        }
        let mut name = [0_u16; 80];
        let len = GetClassNameW(hwnd, name.as_mut_ptr(), name.len() as i32).max(0) as usize;
        [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "#32768",
        ]
        .iter()
        .any(|cls| cls.encode_utf16().eq(name[..len].iter().copied()))
    }
}
fn window_bounds(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut r: RECT = zeroed();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        ) < 0
            && GetWindowRect(hwnd, &mut r) == 0
        {
            return None;
        }
        (r.right > r.left && r.bottom > r.top).then_some(r)
    }
}
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}
fn point(p: POINT) -> Point {
    Point::new(p.x as f32, p.y as f32)
}
struct Tray {
    data: NOTIFYICONDATAW,
    active: bool,
    taskbar_created: u32,
}
impl Tray {
    unsafe fn new(hwnd: HWND, hinst: *mut std::ffi::c_void) -> Self {
        let own = LoadIconW(hinst, ICON_ID as usize as *const u16);
        let icon = if own.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            own
        };
        let mut data: NOTIFYICONDATAW = zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ID;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = icon;
        let tip = wide("划迹 · 鼠标手势");
        data.szTip[..tip.len()].copy_from_slice(&tip);
        let active = Shell_NotifyIconW(NIM_ADD, &data) != 0;
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        Self {
            data,
            active,
            taskbar_created,
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.data);
        }
    }
}

unsafe extern "system" fn controller_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SHOW_SETTINGS => {
            show_settings();
            return 0;
        }
        WM_STOP => {
            EndMenu();
            PostQuitMessage(0);
            return 0;
        }
        WM_TRAY => {
            if lp as u32 == WM_LBUTTONUP {
                show_settings();
            }
            if lp as u32 == WM_RBUTTONUP {
                tray_menu(hwnd);
            }
            return 0;
        }
        _ => {
            if msg >= 0xC000 {
                TRAY.with(|tray| {
                    if let Some(tray) = tray
                        .borrow_mut()
                        .as_mut()
                        .filter(|t| t.taskbar_created == msg)
                    {
                        tray.active = Shell_NotifyIconW(NIM_ADD, &tray.data) != 0;
                    }
                });
            }
        }
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}
unsafe fn show_settings() {
    let hwnd = MAIN_WINDOW.with(Cell::get);
    if !hwnd.is_null() && IsWindow(hwnd) != 0 {
        ShowWindowAsync(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
    } else {
        REQUEST_SETTINGS.with(|sender| {
            if let Some(sender) = sender.borrow().as_ref() {
                let _ = sender.try_send(());
            }
        });
    }
}
unsafe fn tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(menu, MF_STRING, 1, wide("打开划迹设置").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, 2, wide("退出划迹").as_ptr());
    let mut p: POINT = zeroed();
    GetCursorPos(&mut p);
    SetForegroundWindow(hwnd);
    let action = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        p.x,
        p.y,
        0,
        hwnd,
        null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match action {
        1 => show_settings(),
        2 => {
            TRAY_EXIT.store(true, Ordering::Release);
            let main = MAIN_WINDOW.with(Cell::get);
            if !main.is_null() {
                PostMessageW(main, WM_CLOSE, 0, 0);
            } else {
                PostQuitMessage(0);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_distinguishes_click_from_drag_and_remembers_foldback() {
        let target = Target {
            root: null_mut(),
            pid: 1,
        };
        let mut stroke = Stroke::new(target, POINT { x: -80, y: -40 });
        assert!(!stroke.extend(POINT { x: -80, y: -40 }));
        assert!(stroke.extend(POINT { x: -79, y: -39 }));
        assert!(stroke.extend(POINT { x: -76, y: -36 }));
        assert!(!stroke.moved);
        assert!(stroke.extend(POINT { x: -110, y: -40 }));
        assert!(stroke.moved);
        assert!(stroke.extend(POINT { x: -80, y: -40 }));
        assert!(stroke.moved);

        let mut stroke = Stroke::new(target, POINT { x: 0, y: 0 });
        assert!(stroke.extend(POINT { x: 0, y: -9 }));
        assert!(!stroke.moved);
        assert!(stroke.extend(POINT { x: 0, y: 9 }));
        assert!(
            stroke.moved,
            "overall span matters even if neither leg is far from the press"
        );

        let mut stroke = Stroke::new(target, POINT { x: 0, y: 0 });
        stroke.extend(POINT { x: 11, y: 0 });
        assert!(!stroke.moved);
        stroke.extend(POINT { x: 12, y: 0 });
        assert!(stroke.moved);
    }

    #[test]
    fn capture_preserves_the_turn_of_a_short_multi_direction_gesture() {
        let target = Target {
            root: null_mut(),
            pid: 1,
        };
        let mut stroke = Stroke::new(target, POINT { x: 190, y: 50 });
        for (x, y) in [
            (186, 52),
            (183, 54),
            (179, 56),
            (176, 58),
            (176, 59),
            (178, 61),
            (181, 63),
            (184, 65),
            (187, 67),
            (191, 69),
        ] {
            stroke.extend(POINT { x, y });
        }
        assert!(stroke.moved);
        assert_eq!(
            resolve_gesture(&Config::default(), &stroke.points, None).and_then(|(_, key)| key),
            Some("Ctrl+R")
        );
        assert!(
            stroke.points.contains(&Point::new(176., 59.)),
            "pixel-scale turn must not be discarded"
        );
    }

    #[test]
    fn screenshot_gestures_allow_compact_pixel_sized_strokes() {
        let cfg = Config::default();
        let cases: &[(&[(i32, i32)], &str)] = &[
            (
                &[(22, 28), (22, 22), (22, 17), (20, 15), (14, 15)],
                "先上后左",
            ),
            (
                &[(20, 20), (24, 22), (29, 25), (32, 27), (27, 30), (21, 32)],
                "重新打开（右尖括号）",
            ),
        ];
        for (points, name) in cases {
            let target = Target {
                root: null_mut(),
                pid: 1,
            };
            let point = |(x, y)| POINT { x, y };
            let mut stroke = Stroke::new(target, point(points[0]));
            for &next in &points[1..] {
                stroke.extend(point(next));
            }
            assert!(
                stroke.moved,
                "compact stroke must reach the capture gate: {name}"
            );
            assert_eq!(
                resolve_gesture(&cfg, &stroke.points, None).map(|(name, _)| name),
                Some(*name)
            );
        }
    }

    #[test]
    fn gesture_runtime_resolves_rename_and_excludes_a_deleted_preset() {
        let mut cfg = Config::default();
        let stroke = [
            Point::new(100.0, 0.0),
            Point::new(0.0, 48.0),
            Point::new(100.0, 96.0),
        ];
        assert_eq!(
            resolve_gesture(&cfg, &stroke, None).and_then(|(_, key)| key),
            Some("Ctrl+R")
        );
        cfg.rename_gesture("refresh", "重载网页").unwrap();
        assert_eq!(
            resolve_gesture(&cfg, &stroke, None),
            Some(("重载网页", Some("Ctrl+R")))
        );
        cfg.delete_preset("refresh");
        assert_eq!(resolve_gesture(&cfg, &stroke, None), None);
        cfg.custom.push(crate::config::CustomGesture {
            id: "custom-refresh".into(),
            name: "新的重载手势".into(),
            shape: gesture::clean_recording(&stroke).unwrap(),
        });
        cfg.bindings.insert("custom-refresh".into(), "F5".into());
        assert_eq!(
            resolve_gesture(&cfg, &stroke, None),
            Some(("新的重载手势", Some("F5")))
        );
    }

    #[test]
    fn application_scope_uses_one_binding_and_respects_exclusion() {
        let mut cfg = Config::default();
        let browser = PathBuf::from(r"C:\浏览器\browser.exe");
        let same_app = Path::new(r"c:\浏览器\Browser.EXE");
        let editor = Path::new(r"D:\编辑器\browser.exe");
        let stroke = [
            Point::new(110., 12.),
            Point::new(20., 58.),
            Point::new(115., 102.),
        ];
        cfg.app_profiles.push(crate::config::AppProfile {
            path: browser.clone(),
            bindings: [("refresh".into(), Some("F5".into()))].into(),
        });
        let key = |config: &Config, path: Option<&Path>| {
            resolve_gesture(config, &stroke, path)
                .and_then(|(_, key)| key)
                .map(str::to_owned)
        };
        assert_eq!(key(&cfg, Some(same_app)).as_deref(), Some("F5"));
        assert_eq!(key(&cfg, Some(editor)).as_deref(), Some("Ctrl+R"));
        assert_eq!(
            key(&cfg, None),
            None,
            "an unknown process must not use an unintended fallback"
        );
        cfg.app_profiles[0].bindings.insert("refresh".into(), None);
        assert_eq!(key(&cfg, Some(same_app)), None);
        assert!(resolve_gesture(&cfg, &stroke, Some(same_app)).is_some());
        cfg.app_profiles[0].bindings.clear();
        assert_eq!(key(&cfg, Some(same_app)).as_deref(), Some("Ctrl+R"));
        cfg.excluded.push(ExcludedApp { path: browser });
        assert!(resolve_gesture(&cfg, &stroke, Some(same_app)).is_none());
    }

    #[test]
    fn kernel_reports_our_integrity_and_image_path() {
        let policy = process_policy(
            unsafe { GetCurrentProcessId() },
            process_integrity(unsafe { GetCurrentProcess() }),
            true,
        );
        assert!(policy.can_inject);
        assert!(policy.path.as_ref().is_some_and(|p| p.is_absolute()));
        assert!(same_app_path(
            Path::new(r"C:\测试\NotePad.exe"),
            Path::new(r"c:\测试\notepad.EXE")
        ));
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and briefly registers a paused mouse hook and tray icon"]
    fn native_runtime_starts_and_unhooks() {
        let (rt, control, tray) = Runtime::start(Config {
            enabled: false,
            ..Config::default()
        })
        .unwrap();
        assert_ne!(rt.hwnd, 0);
        assert!(
            tray,
            "could not register an icon in the interactive desktop tray"
        );
        control.update(Config {
            enabled: false,
            ..Config::default()
        });
        let hwnd = rt.hwnd as HWND;
        assert!(matches!(
            rt.show_requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        // Emulate the tray/second-launch request without sending actual input.
        assert_ne!(unsafe { PostMessageW(hwnd, WM_SHOW_SETTINGS, 0, 0) }, 0);
        assert_eq!(
            rt.show_requests.recv_timeout(Duration::from_secs(3)),
            Ok(())
        );
        drop(rt);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
    }
}
