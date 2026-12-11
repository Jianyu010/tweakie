//! Synthetic Unicode text input: one `KEYEVENTF_UNICODE` down/up pair per UTF-16 code unit.
//!
//! The focus check and the foreground check happen in the UI Automation worker immediately
//! before this call; nothing here reads the screen or decides where the text goes. The text is
//! sent in bounded batches so a long request cannot build one oversized `SendInput` call, and a
//! refusal is reported as a count, never by echoing what was typed.

use std::mem::size_of;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY, VK_CONTROL,
};

/// Code units per `SendInput` call: each becomes a key-down and a key-up event.
const BATCH: usize = 64;

/// 'V' is the virtual-key code the paste shortcut uses.
const V: u16 = 0x56;

/// Why input injection stopped. Neither variant carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendError {
    /// The system accepted none of the events: most often another process is at a higher
    /// integrity level, so nothing was typed.
    Refused,
    /// The system accepted only part of the events: the target received a prefix.
    Partial,
}

/// Type `text` into whatever holds the keyboard focus. The caller has already established that
/// this is the node it focused.
pub(crate) fn send_text(text: &str) -> Result<(), SendError> {
    let units: Vec<u16> = text.encode_utf16().collect();
    for batch in units.chunks(BATCH) {
        let mut inputs = Vec::with_capacity(batch.len() * 2);
        for unit in batch {
            inputs.push(event(*unit, KEYEVENTF_UNICODE));
            inputs.push(event(
                *unit,
                KEYBD_EVENT_FLAGS(KEYEVENTF_UNICODE.0 | KEYEVENTF_KEYUP.0),
            ));
        }
        // SAFETY: every entry is a fully initialized keyboard event of the size passed.
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            return Err(if sent == 0 {
                SendError::Refused
            } else {
                SendError::Partial
            });
        }
    }
    Ok(())
}

/// Press Ctrl+V into whatever holds the keyboard focus. The caller has written the text to the
/// clipboard and established that the focus is the node it focused. A partial insertion releases
/// both keys before reporting, so a chord cut in half cannot leave Control held down.
pub(crate) fn send_paste_chord() -> Result<(), SendError> {
    let inputs = paste_events();
    // SAFETY: every entry is a fully initialized keyboard event of the size passed.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        if sent != 0 {
            // SendInput inserts a prefix; an up for a key that did go down frees it, and an up
            // for one that did not is harmless.
            let releases = [key_event(V, true), key_event(VK_CONTROL.0, true)];
            // SAFETY: every entry is a fully initialized keyboard event of the size passed.
            let _ = unsafe { SendInput(&releases, size_of::<INPUT>() as i32) };
            return Err(SendError::Partial);
        }
        return Err(SendError::Refused);
    }
    Ok(())
}

/// The chord in one `SendInput` call: Ctrl down, V down, V up, Ctrl up. One call keeps another
/// program from interleaving its own key events between the halves.
fn paste_events() -> [INPUT; 4] {
    [
        key_event(VK_CONTROL.0, false),
        key_event(V, false),
        key_event(V, true),
        key_event(VK_CONTROL.0, true),
    ]
}

/// One key event for a virtual-key code.
fn key_event(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up {
                    KEYBD_EVENT_FLAGS(KEYEVENTF_KEYUP.0)
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// One keyboard event for a Unicode code unit (`VK_PACKET` with the scan code carrying the
/// character).
fn event(scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_character_becomes_a_down_and_an_up_event() {
        let down = event(b'A' as u16, KEYEVENTF_UNICODE);
        let up = event(
            b'A' as u16,
            KEYBD_EVENT_FLAGS(KEYEVENTF_UNICODE.0 | KEYEVENTF_KEYUP.0),
        );
        // SAFETY: both events were built by `event`, so the keyboard union member is active.
        let (down, up) = unsafe { (down.Anonymous.ki, up.Anonymous.ki) };
        assert_eq!(down.wScan, b'A' as u16);
        assert_eq!(down.wVk, VIRTUAL_KEY(0));
        assert_eq!(down.dwFlags.0 & KEYEVENTF_UNICODE.0, KEYEVENTF_UNICODE.0);
        assert_eq!(down.dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_ne!(up.dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
    }

    #[test]
    fn the_paste_chord_holds_ctrl_around_v() {
        let events = paste_events();
        // SAFETY: every event was built by `key_event`, so the keyboard union member is active.
        let keys: Vec<_> = events
            .iter()
            .map(|input| unsafe { input.Anonymous.ki })
            .collect();
        assert_eq!(
            keys.iter().map(|key| key.wVk.0).collect::<Vec<_>>(),
            vec![VK_CONTROL.0, 0x56, 0x56, VK_CONTROL.0]
        );
        assert_eq!(
            keys.iter()
                .map(|key| key.dwFlags.0 & KEYEVENTF_KEYUP.0 != 0)
                .collect::<Vec<_>>(),
            vec![false, false, true, true]
        );
    }

    #[test]
    fn a_long_text_is_split_into_bounded_batches() {
        let units: Vec<u16> = "é".repeat(200).encode_utf16().collect();
        assert_eq!(units.len(), 200);
        assert_eq!(units.len().div_ceil(BATCH), 4);
        assert!(units.chunks(BATCH).all(|batch| batch.len() <= BATCH));
    }
}
