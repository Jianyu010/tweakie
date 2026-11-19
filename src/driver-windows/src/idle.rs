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
    Ok(Some(idle_from_ticks(now, u64::from(info.dwTime))))
}

/// The idle time from two millisecond tick counts. A rolled-back or equal clock saturates at
/// zero instead of wrapping into a huge duration.
fn idle_from_ticks(now: u64, last_input: u64) -> Duration {
    Duration::from_millis(now.saturating_sub(last_input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_become_a_duration() {
        assert_eq!(idle_from_ticks(4_500, 1_000), Duration::from_millis(3_500));
    }

    #[test]
    fn a_clock_before_the_last_input_saturates() {
        assert_eq!(idle_from_ticks(1_000, 5_000), Duration::ZERO);
        assert_eq!(idle_from_ticks(7_000, 7_000), Duration::ZERO);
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
