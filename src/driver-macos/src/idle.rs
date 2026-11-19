//! How long since the user's last input (`CGEventSourceSecondsSinceLastEventType`).
//!
//! The combined session event source is system-wide, needs no accessibility or screen-recording
//! permission, and is read fresh on each call. `kCGAnyInputEventType` is not exposed as a named
//! constant by the bindings, so it is passed as its documented raw value.

use std::time::Duration;

use driver::Result;
use objc2_core_graphics::{CGEventSource, CGEventSourceStateID, CGEventType};

/// `kCGAnyInputEventType`.
const ANY_INPUT_EVENT: CGEventType = CGEventType(0xFFFF_FFFF);

/// The idle duration, or `None` when the framework answers with a value that cannot be a
/// duration (not finite, negative or beyond `Duration`'s range).
pub(crate) fn idle_time() -> Result<Option<Duration>> {
    let seconds = CGEventSource::seconds_since_last_event_type(
        CGEventSourceStateID::CombinedSessionState,
        ANY_INPUT_EVENT,
    );
    Ok(idle_from_seconds(seconds))
}

fn idle_from_seconds(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_become_a_duration() {
        assert_eq!(idle_from_seconds(2.5), Some(Duration::from_millis(2_500)));
        assert_eq!(idle_from_seconds(0.0), Some(Duration::ZERO));
    }

    #[test]
    fn an_impossible_value_is_unknown() {
        assert_eq!(idle_from_seconds(-1.0), None);
        assert_eq!(idle_from_seconds(f64::NAN), None);
        assert_eq!(idle_from_seconds(f64::INFINITY), None);
        assert_eq!(idle_from_seconds(f64::MAX), None);
    }

    #[test]
    fn the_os_query_does_not_panic() {
        assert!(idle_time().is_ok());
    }
}
