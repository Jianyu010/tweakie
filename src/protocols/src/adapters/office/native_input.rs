//! Native keyboard input for the Excel cell write (#554).
//!
//! Excel keeps a COM `Range.Value2` assignment out of its undo history, while the same value
//! entered by keyboard is one undo step. The write therefore selects its cell and types the
//! value, then commits it with Ctrl+Enter, which fills the whole selected range in one edit and
//! records exactly one undo entry. Each character is a `KEYEVENTF_UNICODE` down/up pair: it
//! reaches the cell as typed text without the input method, and no clipboard is touched.
//!
//! The caller has already proved that Excel is the foreground app and that its grid holds the
//! keyboard focus. Nothing here reads the screen, decides where the text goes, or echoes it: a
//! refusal is reported as a count.

use std::mem::size_of;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY,
};

/// Code units per `SendInput` call: each becomes a key-down and a key-up event.
const BATCH: usize = 64;

const VK_CONTROL: u16 = 0x11;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_DELETE: u16 = 0x2E;

/// Why input injection stopped. Neither variant carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputError {
    /// The system accepted none of the events: most often another process is at a higher
    /// integrity level, so nothing was typed.
    Refused,
    /// The system accepted only part of the events: the target received a prefix.
    Partial,
}

/// How far a Ctrl+Enter commit got. The commit key is sent in its own batch after the
/// modifier, so "not delivered" cannot hide a commit that already landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    /// Every event was accepted: the entry is committed into the whole selection.
    Delivered,
    /// Return's key-down was accepted but its key-up was not, so the commit most likely
    /// landed; the caller must verify the cell instead of reporting no write.
    MaybeDelivered,
    /// No commit event was accepted: the editor still holds an uncommitted entry.
    NotDelivered,
}

/// The keys this adapter presses. Escape abandons an uncommitted entry; Delete clears a cell's
/// contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CellKey {
    Escape,
    Delete,
}

/// Type `text` into whatever holds the keyboard focus. The caller has already established that
/// this is the grid of the checked workbook.
pub(crate) fn type_text(text: &str) -> Result<(), InputError> {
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
        send(&inputs)?;
    }
    Ok(())
}

/// Commit the typed entry with Ctrl+Enter, which enters it into every selected cell and keeps
/// the selection. The events land in order (Ctrl-down, Return-down, Return-up, Ctrl-up), so a
/// partially accepted batch is read by how many landed: once Return-down is in, the commit
/// happened even if the rest of the batch was refused.
pub(crate) fn commit_entry() -> CommitOutcome {
    const RETURN_DOWN: usize = 2;
    let inputs = [
        key_event(VK_CONTROL, false),
        key_event(VK_RETURN, false),
        key_event(VK_RETURN, true),
        key_event(VK_CONTROL, true),
    ];
    let sent = send_count(&inputs);
    if sent == inputs.len() {
        return CommitOutcome::Delivered;
    }
    // A key that is not down ignores its release.
    release_keys();
    if sent >= RETURN_DOWN {
        CommitOutcome::MaybeDelivered
    } else {
        CommitOutcome::NotDelivered
    }
}

/// Press one of the cell keys above. A batch the system accepted only in part is followed by a
/// release of every key, so the caller's cleanup key cannot arrive with a modifier still down.
pub(crate) fn press(key: CellKey) -> Result<(), InputError> {
    let inputs = match key {
        CellKey::Escape => vec![key_event(VK_ESCAPE, false), key_event(VK_ESCAPE, true)],
        CellKey::Delete => vec![key_event(VK_DELETE, false), key_event(VK_DELETE, true)],
    };
    let result = send(&inputs);
    if result == Err(InputError::Partial) {
        release_keys();
    }
    result
}

/// Release every key this module presses. A key that is not down ignores the release.
fn release_keys() {
    let inputs = [VK_CONTROL, VK_RETURN, VK_ESCAPE, VK_DELETE].map(|key| key_event(key, true));
    let _ = send(&inputs);
}

fn send(inputs: &[INPUT]) -> Result<(), InputError> {
    let sent = send_count(inputs);
    if sent == inputs.len() {
        Ok(())
    } else if sent == 0 {
        Err(InputError::Refused)
    } else {
        Err(InputError::Partial)
    }
}

/// How many of `inputs` the system inserted, in order.
fn send_count(inputs: &[INPUT]) -> usize {
    // SAFETY: every entry is a fully initialized keyboard event of the size passed.
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) as usize }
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

fn key_event(key: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(key),
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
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
        // SAFETY: both events were built by `event`, which initializes the keyboard arm.
        unsafe {
            assert_ne!(
                down.Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0,
                KEYEVENTF_KEYUP.0
            );
            assert_eq!(
                up.Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0,
                KEYEVENTF_KEYUP.0
            );
            assert_eq!(down.Anonymous.ki.wScan, b'A' as u16);
            assert_eq!(down.Anonymous.ki.wVk.0, 0);
        }
    }

    #[test]
    fn the_event_matches_the_size_send_input_expects() {
        // `SendInput` rejects a batch whose size is not the platform's `INPUT`.
        assert_eq!(size_of::<INPUT>(), 40);
    }
}
