//! A one-shot paint clock. It does not change the system timer resolution or
//! run while the trail is unchanged. This is a pacing target, not a vsync fence.

use crate::gesture::Point;
use std::{
    mem::{size_of, zeroed},
    ptr::null,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, POINT, WAIT_OBJECT_0},
    Graphics::Gdi::{
        EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW, ENUM_CURRENT_SETTINGS,
        HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
    },
    System::Threading::{
        CancelWaitableTimer, CreateWaitableTimerExW, SetWaitableTimer,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
    },
    UI::WindowsAndMessaging::{MsgWaitForMultipleObjectsEx, MWMO_INPUTAVAILABLE, QS_ALLINPUT},
};

pub(super) const STANDARD_INTERVAL: Duration = Duration::from_millis(16);
const MAX_HZ: u32 = 240;

pub(super) struct PaintTimer(HANDLE);

pub(super) enum Wake {
    Due,
    Message,
    Error,
}

impl PaintTimer {
    pub(super) fn new() -> Option<Self> {
        // Unsupported Windows versions keep the regular paint loop.
        let handle = unsafe {
            CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        (!handle.is_null()).then_some(Self(handle))
    }

    pub(super) fn arm(&self, delay: Duration) -> bool {
        // A negative value means relative time in units of 100 ns. Round up.
        let ticks = delay.as_nanos().div_ceil(100).max(1).min(i64::MAX as u128) as i64;
        unsafe { SetWaitableTimer(self.0, &-ticks, 0, None, null(), 0) != 0 }
    }

    pub(super) fn cancel(&self) {
        unsafe {
            CancelWaitableTimer(self.0);
        }
    }

    pub(super) fn wait(&self) -> Wake {
        let ready = unsafe {
            MsgWaitForMultipleObjectsEx(1, &self.0, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if ready == WAIT_OBJECT_0 {
            Wake::Due
        } else if ready == WAIT_OBJECT_0 + 1 {
            Wake::Message
        } else {
            Wake::Error
        }
    }
}

impl Drop for PaintTimer {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
pub(super) struct DisplayClock {
    monitor: Option<HMONITOR>,
    rate: u32,
}

impl DisplayClock {
    pub(super) fn invalidate(&mut self) {
        self.monitor = None;
    }

    pub(super) fn period(&mut self, point: Point) -> Duration {
        let point = POINT {
            x: point.x as i32,
            y: point.y as i32,
        };
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        if self.monitor != Some(monitor) {
            self.monitor = Some(monitor);
            self.rate = monitor_rate(monitor).unwrap_or(60);
        }
        display_period(self.rate)
    }
}

fn monitor_rate(monitor: HMONITOR) -> Option<u32> {
    unsafe {
        let mut info: MONITORINFOEXW = zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, &mut info.monitorInfo) == 0 {
            return None;
        }
        let mut mode: DEVMODEW = zeroed();
        mode.dmSize = size_of::<DEVMODEW>() as u16;
        (EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) != 0)
            .then_some(mode.dmDisplayFrequency)
    }
}

fn display_period(hz: u32) -> Duration {
    if hz < 24 {
        STANDARD_INTERVAL
    } else {
        Duration::from_nanos(1_000_000_000_u64.div_ceil(u64::from(hz.min(MAX_HZ))))
    }
}

/// If frame work already consumes > about one fifth of the period, back off.
/// 48 ms is only a scheduling ceiling; a synchronous OS call can take longer.
pub(super) fn paint_budget(period: Duration, cost: Duration) -> Duration {
    period.max(cost.saturating_mul(5).min(Duration::from_millis(48)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_period_uses_monitor_rate_with_safe_fallback_and_cap() {
        assert_eq!(display_period(0), STANDARD_INTERVAL);
        assert_eq!(display_period(1), STANDARD_INTERVAL);
        assert_eq!(display_period(60), Duration::from_nanos(16_666_667));
        assert_eq!(display_period(30), Duration::from_nanos(33_333_334));
        assert_eq!(display_period(160), Duration::from_micros(6250));
        assert_eq!(display_period(240), display_period(480));
    }

    #[test]
    fn slow_frame_increases_interval_with_a_limit() {
        let period = display_period(160);
        assert_eq!(paint_budget(period, Duration::from_micros(450)), period);
        assert_eq!(
            paint_budget(period, Duration::from_millis(4)),
            Duration::from_millis(20)
        );
        assert_eq!(
            paint_budget(period, Duration::from_millis(100)),
            Duration::from_millis(48)
        );
    }

    #[test]
    #[ignore = "depends on Windows high-resolution waitable timers and the interactive display"]
    fn native_timer_and_display_mode_can_be_queried() {
        let timer = PaintTimer::new().expect("high-resolution timer on Windows 10 1803 or newer");
        assert!(timer.arm(Duration::from_millis(3)));
        // A message or display event is allowed to wake this thread as well.
        let mut message = unsafe { zeroed() };
        loop {
            match timer.wait() {
                Wake::Due => break,
                Wake::Error => panic!("waiting for the paint timer failed"),
                Wake::Message => unsafe {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};
                    PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE);
                },
            }
        }
        let mut display = DisplayClock::default();
        let period = display.period(Point::new(0., 0.));
        assert!((Duration::from_millis(4)..=Duration::from_millis(42)).contains(&period));
        eprintln!("detected trail frame interval: {period:?}");
    }
}
