//! How long since the user's last input (`GetLastInputInfo`).
//!
//! The value is session-wide: keyboard and mouse input delivered to the interactive desktop
//! resets it, and the call needs no permission. It is what a proactive trigger uses to tell "the
//! user is away" from "the user is working", and it is read fresh on each call.

use std::mem::size_of;
use std::time::Duration;

use driver::{DriverError, Result};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// The idle duration, or an error when the system call fails (it is available on every
/// supported Windows version, so a failure is unexpected rather than "unsupported").
pub(crate) fn idle_time() -> Result<Option<Duration>> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: the struct is initialized and `cbSize` names its own size, as the API requires;
    // the call only writes `dwTime`.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return Err(DriverError::Os {
            operation: "idle_time",
            message: "GetLastInputInfo failed".into(),
        });
    }
    // SAFETY: no pointer arguments and no state read.
    let now = unsafe { GetTickCount64() };
    Ok(Some(idle_from_ticks(now, info.dwTime)))
}

/// The idle time from two millisecond tick counts. `dwTime` is a 32-bit `GetTickCount` value
/// that wraps every 49.7 days, so only the low 32 bits of `now` take part: the subtraction wraps
/// with the tick counter and stays correct for any idle time below the wrap.
fn idle_from_ticks(now: u64, last_input: u32) -> Duration {
    Duration::from_millis(u64::from((now as u32).wrapping_sub(last_input)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 49.7 days, the 32-bit tick period.
    const WRAP: u64 = 1 << 32;

    #[test]
    fn ticks_become_a_duration() {
        assert_eq!(idle_from_ticks(4_500, 1_000), Duration::from_millis(3_500));
        assert_eq!(idle_from_ticks(7_000, 7_000), Duration::ZERO);
    }

    #[test]
    fn a_long_uptime_still_measures_the_last_input() {
        // 100 days of uptime, last input 40 days ago: the naive 64-bit subtraction would
        // report about 60 days plus a wrapped remainder.
        let uptime = 100 * 24 * 3_600_000;
        let last_input = (60u64 * 24 * 3_600_000) as u32;
        let idle = idle_from_ticks(uptime, last_input);
        assert_eq!(idle, Duration::from_millis(uptime - 60 * 24 * 3_600_000));
        assert!(idle < Duration::from_millis(WRAP));
    }

    #[test]
    fn the_os_query_answers_without_a_permission() {
        assert!(
            idle_time()
                .expect("GetLastInputInfo is available")
                .is_some()
        );
    }
}
