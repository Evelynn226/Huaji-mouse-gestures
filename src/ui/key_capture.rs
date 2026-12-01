//! One-shot shortcut recording on the settings window's GUI thread. This is
//! not a global hook: Windows/shell shortcuts that are not delivered to the
//! focused window (e.g. Ctrl+Alt+Del and some Win combinations) cannot be read
//! or blocked here. Esc cancels whenever its keydown reaches this window.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ptr,
    rc::{Rc, Weak},
};

use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::{
                GetFocus, GetKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
                VK_LWIN, VK_MENU, VK_PAUSE, VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN,
                VK_SHIFT, VK_SNAPSHOT,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId, PostMessageW,
                RegisterWindowMessageW, WA_INACTIVE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_CHAR,
                WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_NCDESTROY, WM_SHOWWINDOW,
                WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    },
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Recorded(String),
    Cancelled,
    Unsupported,
}

#[derive(Default)]
pub(super) struct Capture {
    session: Rc<Session>,
}

impl Capture {
    pub(super) fn start(&mut self, hwnd: isize) -> Result<(), String> {
        let hwnd = hwnd as HWND;
        if hwnd.is_null()
            || unsafe { GetWindowThreadProcessId(hwnd, ptr::null_mut()) != GetCurrentThreadId() }
        {
            return Err("无法录入：设置窗口无效或不在当前界面线程。".into());
        }
        if !focused(hwnd) {
            return Err("请先聚焦设置窗口，再录入快捷键。".into());
        }

        if !self.session.binding.get().is_some_and(|b| b.hwnd == hwnd) {
            detach(&self.session);
            *self.session.state.borrow_mut() = State::default();
            let fence =
                unsafe { RegisterWindowMessageW(w!("Huaji.KeyCapture.TranslationFence.v1")) };
            if fence == 0 {
                return Err("无法初始化快捷键录入消息。".into());
            }
            let id = NEXT_ID
                .try_with(|next| {
                    let id = next.get().checked_add(1)?;
                    next.set(id);
                    Some(id)
                })
                .ok()
                .flatten()
                .ok_or_else(|| "无法创建快捷键录入会话。".to_owned())?;
            let binding = Binding { hwnd, id, fence };
            SESSIONS.with(|sessions| {
                sessions
                    .borrow_mut()
                    .insert(id, Rc::downgrade(&self.session));
            });
            self.session.binding.set(Some(binding));
            // Both registration and removal are on the HWND's owning thread.
            // The ID is a lookup token, not a Rust pointer.
            if unsafe { SetWindowSubclass(hwnd, Some(window_proc), id, 0) } == 0 {
                detach(&self.session);
                return Err("无法启用设置窗口的快捷键录入。".into());
            }
        }

        // A modifier may already have been held when the Record button was clicked.
        // GetKeyState reads this GUI thread's queue state, not global async input.
        let modifiers = MOD_KEYS.iter().enumerate().fold(0, |bits, (index, &key)| {
            bits | (u8::from(unsafe { GetKeyState(i32::from(key)) } < 0) << index)
        });
        let state = &mut *self.session.state.borrow_mut();
        state.armed = true;
        state.outcome = None;
        state.mods = modifiers;
        Ok(())
    }

    pub(super) fn stop(&mut self) {
        let mut state = self.session.state.borrow_mut();
        state.armed = false;
        state.outcome = None;
        drop(state);
        detach_if_idle(&self.session);
    }

    pub(super) fn active(&self) -> bool {
        self.session.state.borrow().armed
    }

    pub(super) fn poll(&mut self) -> Option<Outcome> {
        if let Some(binding) = self.session.binding.get() {
            if !focused(binding.hwnd) {
                self.session.state.borrow_mut().blur();
            }
        }
        let outcome = self.session.state.borrow_mut().outcome.take();
        detach_if_idle(&self.session);
        outcome
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        detach(&self.session);
    }
}

#[derive(Clone, Copy)]
struct Binding {
    hwnd: HWND,
    id: usize,
    fence: u32,
}

#[derive(Default)]
struct Session {
    binding: Cell<Option<Binding>>,
    state: RefCell<State>,
}

thread_local! {
    static NEXT_ID: Cell<usize> = const { Cell::new(0) };
    static SESSIONS: RefCell<BTreeMap<usize, Weak<Session>>> = const { RefCell::new(BTreeMap::new()) };
}

fn focused(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd && GetFocus() == hwnd }
}

fn detach(session: &Session) {
    if let Some(binding) = session.binding.take() {
        // Invalidate the lookup first, even if removal happens to fail. No
        // callback can dereference stale user data (including during teardown).
        let _ = SESSIONS.try_with(|sessions| sessions.borrow_mut().remove(&binding.id));
        unsafe { RemoveWindowSubclass(binding.hwnd, Some(window_proc), binding.id) };
    }
}

fn detach_if_idle(session: &Session) {
    if session.state.borrow().idle() {
        detach(session);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _ref_data: usize,
) -> LRESULT {
    let session = SESSIONS
        .try_with(|sessions| sessions.borrow().get(&id).and_then(Weak::upgrade))
        .ok()
        .flatten();
    if let Some(session) = session {
        if let Some(binding) = session
            .binding
            .get()
            .filter(|b| b.hwnd == hwnd && b.id == id)
        {
            if msg == WM_NCDESTROY {
                session.state.borrow_mut().blur();
                detach(&session);
            } else if handle_message(&session, binding, msg, wparam, lparam) {
                detach_if_idle(&session);
                return 0;
            } else {
                detach_if_idle(&session);
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn handle_message(session: &Session, b: Binding, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    let bits = lparam as u32;
    if msg == b.fence && wparam == b.id {
        let again = session.state.borrow_mut().on_fence();
        if again {
            post_fence(session, b);
        }
        return true;
    }
    if msg == WM_KILLFOCUS
        || (matches!(msg, WM_ACTIVATEAPP | WM_SHOWWINDOW) && wparam == 0)
        || (msg == WM_ACTIVATE && wparam as u16 == WA_INACTIVE as u16)
    {
        session.state.borrow_mut().blur();
        return false;
    }
    if matches!(msg, WM_CHAR | WM_DEADCHAR | WM_SYSCHAR | WM_SYSDEADCHAR) {
        return session.state.borrow().characters.contains(&scan(bits));
    }
    let down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    if !focused(b.hwnd) {
        session.state.borrow_mut().blur();
        return false;
    }
    let (handled, fence) = {
        let mut state = session.state.borrow_mut();
        let vk = wparam as u16;
        let handled = state.key(vk, bits, down);
        let alt_code = !down
            && matches!(vk, VK_MENU | VK_LMENU | VK_RMENU)
            && std::mem::take(&mut state.alt_code);
        let fence = (handled || alt_code) && state.ignore_translation(scan(bits), alt_code);
        (handled, fence)
    };
    if fence {
        post_fence(session, b);
    }
    handled
}

fn post_fence(session: &Session, b: Binding) {
    // winit has already called TranslateMessage before DispatchMessageW. Any
    // matching char/deadchar is already queued, typically AFTER the keydown and
    // potentially even after the keyup. Keep the filter until this marker.
    if unsafe { PostMessageW(b.hwnd, b.fence, b.id, 0) } == 0 {
        // If the queue is full, keep the narrow scan filter and retry on the
        // next swallowed keydown rather than leaking the translated character.
        session.state.borrow_mut().fence_posted = false;
    }
}

#[derive(Default)]
struct State {
    armed: bool,
    mods: u8,
    alt_code: bool,
    outcome: Option<Outcome>,
    // Key presses hidden from winit, whose repeat/release also must stay hidden.
    swallowed: Vec<u16>,
    // Scan code + extended flag of translated characters still in the queue.
    characters: Vec<u16>,
    fence_posted: bool,
    fence_dirty: bool,
}

impl State {
    fn idle(&self) -> bool {
        !self.armed && !self.alt_code && self.swallowed.is_empty() && self.characters.is_empty()
    }

    fn blur(&mut self) {
        if self.armed {
            self.finish(Outcome::Cancelled);
        }
        // Releases may be delivered to a different window. Never suppress a
        // subsequent fresh press after this window regains focus.
        self.swallowed.clear();
        self.mods = 0;
        self.alt_code = false;
        if !self.fence_posted {
            self.characters.clear();
        }
    }

    fn finish(&mut self, outcome: Outcome) {
        self.armed = false;
        self.outcome = Some(outcome);
    }

    fn key(&mut self, vk: u16, bits: u32, down: bool) -> bool {
        let repeat = bits & (1 << 30) != 0;
        let key = sided(vk, bits);
        let modifier = MOD_KEYS.iter().position(|&modifier| modifier == key);
        // Keep the physical identity if Num Lock or Shift changes a keypad
        // key's VK between the press and release. A zero scan falls back to VK.
        let identity = match scan(bits) {
            0 => 0x200 + key,
            scan => scan,
        };
        let swallowed = self
            .swallowed
            .iter()
            .position(|&previous| previous == identity);
        if !down {
            if let Some(index) = modifier {
                self.mods &= !(1 << index);
            }
            if let Some(index) = swallowed {
                self.swallowed.swap_remove(index);
                return true;
            }
            if self.armed && vk == VK_SNAPSHOT {
                // Some keyboards deliver only PrintScreen keyup to the window.
                self.finish(record(self.mods, vk, bits));
                return true;
            }
            // A key pressed before arming must be released to winit normally.
            return false;
        }
        if !self.armed {
            if let Some(index) = swallowed {
                if repeat {
                    return true;
                }
                // A fresh press proves the preceding release was never sent.
                self.swallowed.swap_remove(index);
            }
            return false;
        }
        // Pause can have no corresponding release. It also does not auto-repeat.
        if !repeat && swallowed.is_none() && vk != VK_PAUSE {
            self.swallowed.push(identity);
        }
        // TranslateMessage can commit Alt+numpad text at Alt release, even
        // if the keydown was already consumed and the draft displayed.
        if self.mods & ALT_MASK != 0
            && (matches!(vk, 0x60..=0x69 | 0x6B)
                || bits & EXTENDED == 0 && matches!(vk, 0x0C | 0x21..=0x28 | 0x2D))
        {
            self.alt_code = true;
        }
        if let Some(index) = modifier {
            self.mods |= 1 << index;
        } else if !repeat {
            self.finish(if vk == VK_ESCAPE {
                Outcome::Cancelled
            } else {
                record(self.mods, vk, bits)
            });
        }
        true
    }

    fn ignore_translation(&mut self, scan: u16, alt_code: bool) -> bool {
        if !self.characters.contains(&scan) {
            self.characters.push(scan);
        }
        if alt_code && !self.characters.contains(&0) {
            self.characters.push(0);
        }
        if self.fence_posted {
            // Another keydown may have translated a message AFTER the marker.
            self.fence_dirty = true;
            false
        } else {
            self.fence_posted = true;
            self.fence_dirty = false;
            true
        }
    }

    fn on_fence(&mut self) -> bool {
        if std::mem::take(&mut self.fence_dirty) {
            true
        } else {
            self.fence_posted = false;
            self.characters.clear();
            false
        }
    }
}

// Pair ordering is used by record() to collapse left/right modifiers to the
// spelling supported by shortcut::parse. In an AltGr layout, Windows may
// deliver synthetic Ctrl together with right Alt; that appears as Ctrl+Alt.
const MOD_KEYS: [u16; 8] = [
    VK_LCONTROL,
    VK_RCONTROL,
    VK_LMENU,
    VK_RMENU,
    VK_LSHIFT,
    VK_RSHIFT,
    VK_LWIN,
    VK_RWIN,
];
const EXTENDED: u32 = 1 << 24;
const ALT_MASK: u8 = 0b11 << 2;

fn scan(bits: u32) -> u16 {
    ((bits >> 16) & 0x1ff) as u16
}

fn sided(vk: u16, bits: u32) -> u16 {
    match vk {
        VK_SHIFT if scan(bits) & 0xff == 0x36 => VK_RSHIFT,
        VK_SHIFT => VK_LSHIFT,
        VK_CONTROL if bits & EXTENDED != 0 => VK_RCONTROL,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU if bits & EXTENDED != 0 => VK_RMENU,
        VK_MENU => VK_LMENU,
        _ => vk,
    }
}

fn record(mods: u8, vk: u16, bits: u32) -> Outcome {
    let key = match vk {
        // Windows reuses VK_RETURN for keypad Enter, distinguished only by
        // the extended flag. The existing shortcut syntax cannot replay it.
        VK_RETURN if bits & EXTENDED != 0 => return Outcome::Unsupported,
        0x30..=0x39 | 0x41..=0x5a => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Numpad{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        _ => {
            let name = match vk {
                0x08 => "Backspace",
                0x09 => "Tab",
                0x0D => "Enter",
                0x13 => "Pause",
                0x14 => "CapsLock",
                0x20 => "Space",
                0x21 => "PageUp",
                0x22 => "PageDown",
                0x23 => "End",
                0x24 => "Home",
                0x25 => "Left",
                0x26 => "Up",
                0x27 => "Right",
                0x28 => "Down",
                0x2C => "PrintScreen",
                0x2D => "Insert",
                0x2E => "Delete",
                0x5D => "Apps",
                0x6A => "NumpadMultiply",
                0x6B => "NumpadAdd",
                0x6D => "NumpadSubtract",
                0x6E => "NumpadDecimal",
                0x6F => "NumpadDivide",
                0x90 => "NumLock",
                0x91 => "ScrollLock",
                // These are Windows OEM key positions; their legends vary by layout.
                0xBA => ";",
                0xBB => "=",
                0xBC => ",",
                0xBD => "-",
                0xBE => ".",
                0xBF => "/",
                0xC0 => "`",
                0xDB => "[",
                0xDC => "\\",
                0xDD => "]",
                0xDE => "'",
                0xE2 => "OEM102",
                _ => return Outcome::Unsupported,
            };
            name.to_owned()
        }
    };
    let mut text = String::new();
    for (index, name) in ["Ctrl+", "Alt+", "Shift+", "Win+"].into_iter().enumerate() {
        if mods & (0b11 << (2 * index)) != 0 {
            text.push_str(name);
        }
    }
    text.push_str(&key);
    match crate::shortcut::parse(&text) {
        Ok(shortcut) if shortcut.key == vk => Outcome::Recorded(text),
        _ => Outcome::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed() -> State {
        State {
            armed: true,
            ..State::default()
        }
    }

    #[test]
    fn records_only_the_first_fresh_main_key_and_drains_its_repeat_and_release() {
        let mut state = armed();
        assert!(state.key(0x0d, 1 << 30, true)); // Enter held before arming.
        assert!(state.armed);
        assert!(!state.key(0x0d, 0, false));
        assert!(state.key(VK_CONTROL, 0, true));
        assert!(state.key(VK_SHIFT, 0x36 << 16, true));
        assert!(state.outcome.is_none());
        assert!(state.key(0x54, 0, true));
        assert_eq!(
            state.outcome,
            Some(Outcome::Recorded("Ctrl+Shift+T".into()))
        );
        assert!(!state.armed);
        assert!(state.key(0x54, 1 << 30, true));
        assert!(state.key(0x54, 0, false));
        assert!(!state.key(0x54, 0, true));
        assert!(state.key(VK_CONTROL, 0, false));
        assert!(state.key(VK_SHIFT, 0x36 << 16, false));
        assert!(state.idle());
    }

    #[test]
    fn releasing_one_modifier_side_does_not_clear_the_other() {
        let mut state = armed();
        assert!(state.key(VK_CONTROL, 0, true));
        assert!(state.key(VK_CONTROL, EXTENDED, true));
        assert!(state.key(VK_CONTROL, 0, false));
        assert!(state.key(VK_RWIN, EXTENDED, true));
        assert!(state.key(0x09, 0, true));
        assert_eq!(
            state.outcome,
            Some(Outcome::Recorded("Ctrl+Win+Tab".into()))
        );
    }

    #[test]
    fn cancels_on_escape_and_when_focus_is_lost() {
        let mut state = armed();
        assert!(state.key(VK_CONTROL, 0, true));
        assert!(state.key(VK_ESCAPE, 0, true));
        assert_eq!(state.outcome, Some(Outcome::Cancelled));
        assert!(state.key(VK_ESCAPE, 1 << 30, true));
        let mut state = armed();
        assert!(state.key(VK_LWIN, EXTENDED, true));
        state.blur();
        assert_eq!(state.outcome, Some(Outcome::Cancelled));
        assert!(state.idle());
        assert!(!state.key(0x09, 0, true));
    }

    #[test]
    fn format_round_trips_supported_virtual_keys() {
        let ordinary = [
            0x08, 0x09, 0x0d, 0x13, 0x14, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28,
            0x2c, 0x2d, 0x2e, 0x5d, 0x6a, 0x6b, 0x6d, 0x6e, 0x6f, 0x90, 0x91, 0xba, 0xbb, 0xbc,
            0xbd, 0xbe, 0xbf, 0xc0, 0xdb, 0xdc, 0xdd, 0xde, 0xe2,
        ];
        for vk in ordinary
            .into_iter()
            .chain(0x30..=0x39)
            .chain(0x41..=0x5a)
            .chain(0x60..=0x69)
            .chain(0x70..=0x87)
        {
            let Outcome::Recorded(text) = record(u8::MAX, vk, 0) else {
                panic!("VK {vk:#x} was not recorded");
            };
            let shortcut = crate::shortcut::parse(&text).unwrap();
            assert_eq!(shortcut.key, vk);
            assert_eq!(
                shortcut.modifiers,
                vec![VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN]
            );
        }
        assert_eq!(record(0, VK_RETURN, EXTENDED), Outcome::Unsupported);
        assert_eq!(record(0, 0xFF, 0), Outcome::Unsupported);
        assert_eq!(record(0b1, 0xBF, 0), Outcome::Recorded("Ctrl+/".into()));
    }

    #[test]
    fn handles_keys_with_only_one_transition() {
        let mut state = armed();
        assert!(state.key(VK_SNAPSHOT, EXTENDED, false));
        assert_eq!(state.outcome, Some(Outcome::Recorded("PrintScreen".into())));
        assert!(state.idle());
        let mut state = armed();
        assert!(state.key(VK_PAUSE, 0, true));
        assert_eq!(state.outcome, Some(Outcome::Recorded("Pause".into())));
        assert!(state.idle());
    }

    #[test]
    fn keypad_release_is_drained_even_if_its_vk_changes() {
        let mut state = armed();
        let bits = 0x4f << 16;
        assert!(state.key(0x61, bits, true));
        assert_eq!(state.outcome, Some(Outcome::Recorded("Numpad1".into())));
        assert!(state.key(0x23, bits, false)); // Keypad 1/End, same scan code.
        assert!(state.idle());
    }

    #[test]
    fn alt_numpad_keeps_a_character_fence_after_alt_release() {
        let mut state = armed();
        let alt_scan = 0x38 << 16;
        assert!(state.key(VK_MENU, alt_scan, true));
        assert!(state.key(0x61, 0x4f << 16, true));
        assert_eq!(state.outcome, Some(Outcome::Recorded("Alt+Numpad1".into())));
        assert!(state.key(0x61, 0x4f << 16, false));
        assert!(state.key(VK_MENU, alt_scan, false));
        let alt_code = std::mem::take(&mut state.alt_code);
        assert!(alt_code);
        assert!(state.ignore_translation(scan(alt_scan), alt_code));
        assert!(state.characters.contains(&0));
        assert!(!state.idle());
        assert!(!state.on_fence());
        assert!(state.idle());
    }

    #[test]
    fn translation_fence_covers_repeat_characters_after_keyup() {
        let mut state = armed();
        let bits = 0x1e << 16;
        assert!(state.key(0x41, bits, true));
        assert!(state.ignore_translation(scan(bits), false));
        assert!(state.key(0x41, bits | (1 << 30), true));
        assert!(!state.ignore_translation(scan(bits), false));
        assert!(state.key(0x41, bits, false));
        assert!(!state.idle());
        assert!(state.characters.contains(&scan(bits)));
        assert!(!state.characters.contains(&scan(0x30 << 16)));
        assert!(state.on_fence());
        assert!(state.characters.contains(&scan(bits)));
        assert!(!state.on_fence());
        assert!(state.idle());
    }
}
