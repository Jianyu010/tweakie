//! Whether the Recorder must pause: the Windows session is locked (ADR-0003).
//!
//! Windows has no Secure Input equivalent, so a password field cannot be detected; the lock
//! screen is the one state where every frame and event must stop. The state is read on each call
//! because the Recorder already polls it on every tick, which avoids a hidden window and a
//! session-notification subscription that could outlive the Recorder.

use std::ffi::c_void;
use std::mem::size_of;

use tweakie_driver::{DriverError, PauseReason, Result};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
    WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::core::PWSTR;

/// `Some(ScreenLocked)` while the current session is locked, `None` while it is usable.
///
/// A failed query, or a session record this driver cannot read, is an error, and the Recorder
/// fails closed on it: it records nothing rather than risk keeping a password prompt or the lock
/// screen.
pub(crate) fn pause() -> Result<Option<PauseReason>> {
    let mut buffer = WtsBuffer::default();
    let mut bytes = 0;
    // SAFETY: a query for this process's own session; `buffer` is freed by its Drop.
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer.0,
            &mut bytes,
        )
    }
    .map_err(|error| DriverError::Os {
        operation: "capture_pause",
        message: format!("could not read the session state: {error}"),
    })?;

    // SAFETY: on success the API allocated a WTSINFOEXW of `bytes` bytes and transferred it to us.
    let locked = unsafe { lock_state(buffer.0, bytes) }.map_err(|message| DriverError::Os {
        operation: "capture_pause",
        message,
    })?;
    Ok(locked.then_some(PauseReason::ScreenLocked))
}

/// Frees the buffer `WTSQuerySessionInformationW` allocates, including on an error path.
#[derive(Default)]
struct WtsBuffer(PWSTR);

impl Drop for WtsBuffer {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: WTS allocated this buffer for this process, and it is freed exactly once.
            unsafe { WTSFreeMemory(self.0.0.cast::<c_void>()) };
        }
    }
}

/// Read `SessionFlags` from a level-1 `WTSINFOEXW`.
///
/// A short buffer or an unknown level is an error, not "unlocked": the Recorder then fails closed
/// instead of recording on a lock screen it cannot identify.
///
/// # Safety
/// `buffer` must point to at least `bytes` readable bytes returned by
/// `WTSQuerySessionInformationW(WTSSessionInfoEx)`.
unsafe fn lock_state(buffer: PWSTR, bytes: u32) -> std::result::Result<bool, String> {
    if buffer.0.is_null() || (bytes as usize) < size_of::<WTSINFOEXW>() {
        return Err("the session information was empty or short".into());
    }
    // SAFETY: the caller guarantees the buffer size, and WTS returns a WTSINFOEXW aligned for it.
    let info = unsafe { &*(buffer.0.cast::<WTSINFOEXW>()) };
    if info.Level != 1 {
        return Err(format!(
            "the session information has unsupported level {}",
            info.Level
        ));
    }
    // SAFETY: `Level == 1` selects the level-1 arm of the union.
    let level1 = unsafe { info.Data.WTSInfoExLevel1 };
    Ok(level_locked(info.Level, level1.SessionFlags))
}

/// The pure part: only a level-1 record with an explicit `WTS_SESSIONSTATE_UNLOCK` resumes
/// recording. `LOCK`, `UNKNOWN`, another level and any value this driver does not know pause, so
/// an unreadable state fails closed.
fn level_locked(level: u32, flags: i32) -> bool {
    level != 1 || flags as u32 != WTS_SESSIONSTATE_UNLOCK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_but_an_explicit_unlock_pauses() {
        use windows::Win32::System::RemoteDesktop::{
            WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNKNOWN,
        };

        assert!(level_locked(1, WTS_SESSIONSTATE_LOCK as i32));
        assert!(!level_locked(1, WTS_SESSIONSTATE_UNLOCK as i32));
        assert!(level_locked(1, WTS_SESSIONSTATE_UNKNOWN as i32));
        assert!(level_locked(1, 123), "an unknown flag fails closed");
        assert!(
            level_locked(0, WTS_SESSIONSTATE_UNLOCK as i32),
            "another level fails closed too"
        );
    }

    #[test]
    #[ignore = "live: needs a real interactive Windows session"]
    fn the_session_state_can_be_read() {
        // A real WTSINFOEXW, whatever the current lock state: this catches a layout or level
        // mismatch that the pure test above cannot. A failed query is a real driver failure.
        assert!(pause().is_ok());
    }

    #[test]
    fn a_missing_session_record_is_an_error() {
        // SAFETY: a null pointer with no bytes is rejected before it is dereferenced.
        assert!(unsafe { lock_state(PWSTR(std::ptr::null_mut()), 0) }.is_err());
    }
}
