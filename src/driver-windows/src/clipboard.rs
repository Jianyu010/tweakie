//! The user clipboard around a `paste`: save a text-only original, write the text, restore.
//!
//! Only plain text is replaced. A clipboard that also holds anything else — an image, files,
//! rich markup a program could lose — is refused before anything is written, so a paste never
//! destroys content Tweakie could not put back. The write compares the clipboard with the save
//! and the restore with what this call wrote: if the user or another program changed it in
//! between, each step refuses rather than overwrite. A failed write puts the saved copy back
//! only while the clipboard is empty or still holds the written text, so a newer copy is never
//! overwritten. The saved and pasted text never appears in an error message.

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_LOCALE, CF_OEMTEXT, CF_TEXT, CF_UNICODETEXT};

/// The formats a text-only clipboard may hold. `CF_LOCALE` describes how the text is encoded;
/// it carries no content of its own.
const TEXT_FORMATS: [u32; 4] = [
    CF_UNICODETEXT.0 as u32,
    CF_TEXT.0 as u32,
    CF_OEMTEXT.0 as u32,
    CF_LOCALE.0 as u32,
];

/// The clipboard content this call must put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Saved {
    /// The clipboard held no formats at all.
    Empty,
    /// The clipboard held text and nothing else.
    Text(String),
}

/// Why the clipboard could not be saved. Neither variant carries any text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SaveError {
    /// The clipboard holds content other than text, which a text write would destroy.
    NotText,
    /// The clipboard could not be opened or read; its content is unknown.
    Unavailable(String),
}

/// The clipboard write's outcome after a paste, or why it could not be put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreError {
    /// Another program (or the user) replaced the clipboard after this call wrote the text; it
    /// was left alone rather than overwritten.
    Changed,
    /// The original could not be written back, or the write could not be verified.
    Failed,
}

/// Whether every format a clipboard reports is one a text write can faithfully replace. An
/// empty format list is a clipboard with no content.
fn text_only(formats: &[u32]) -> bool {
    formats.iter().all(|format| TEXT_FORMATS.contains(format))
}

/// Whether the clipboard still holds exactly what this call wrote, so putting the original back
/// is a restore rather than an overwrite of someone else's change.
fn ours(current: Option<&str>, written: &str) -> bool {
    current.is_some_and(|current| current == written)
}

/// Save the clipboard's text-only content. Refuses a clipboard holding anything else without
/// modifying it.
pub(crate) fn save() -> Result<Saved, SaveError> {
    open().map_err(SaveError::Unavailable)?;
    let result = (|| {
        let formats = formats();
        if formats.is_empty() {
            return Ok(Saved::Empty);
        }
        if !text_only(&formats) {
            return Err(SaveError::NotText);
        }
        // SAFETY: reads the clipboard opened above; the handle stays owned by the clipboard.
        let available = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32) }.is_ok();
        if !available {
            // A text clipboard without the Unicode format cannot be reproduced faithfully.
            return Err(SaveError::NotText);
        }
        let text = read_unicode_text()?;
        Ok(Saved::Text(text))
    })();
    close();
    result
}

/// Why the clipboard write stopped. No variant carries any text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteError {
    /// The clipboard no longer holds what was saved, so writing would destroy a newer copy.
    Changed,
    /// The write failed before the clipboard was emptied: the original is still in place.
    Untouched(String),
    /// The write or its read-back failed after the clipboard was emptied: the original may have
    /// to go back.
    Failed(String),
}

/// Replace the clipboard with `text`, but only if it still holds `saved`. The caller has already
/// saved the original; the comparison closes the gap between that save and this write, so a copy
/// the user made meanwhile is refused rather than overwritten. The write is read back once.
pub(crate) fn write(saved: &Saved, text: &str) -> Result<(), WriteError> {
    // The clipboard text format is NUL-terminated, so a NUL inside the text cannot be written or
    // read back faithfully. Refuse before the clipboard is touched rather than lose the original.
    if text.contains('\0') {
        return Err(WriteError::Untouched(
            "the text contains a NUL character, which the clipboard cannot hold".into(),
        ));
    }
    open().map_err(WriteError::Untouched)?;
    let result = (|| {
        if !still_saved(saved) {
            return Err(WriteError::Changed);
        }
        empty().map_err(WriteError::Untouched)?;
        put_text(text).map_err(WriteError::Failed)?;
        // One read-back, no retry: a write that did not take is reported, and the caller can put
        // the original back.
        if ours(read_unicode_text().ok().as_deref(), text) {
            Ok(())
        } else {
            Err(WriteError::Failed(
                "the clipboard text could not be verified after the write".into(),
            ))
        }
    })();
    close();
    result
}

/// Put `saved` back only when the clipboard still holds `written`; otherwise report the change
/// and leave the clipboard alone. The write is read back once, so a restore that did not take is
/// reported rather than assumed.
pub(crate) fn restore(saved: &Saved, written: &str) -> Result<(), RestoreError> {
    open().map_err(|_| RestoreError::Failed)?;
    let result = (|| {
        if !ours(read_unicode_text().ok().as_deref(), written) {
            return Err(RestoreError::Changed);
        }
        write_back(saved)
    })();
    close();
    result
}

/// Put `saved` back after a write failed once the clipboard was emptied. The restore is only
/// safe while the clipboard is still empty or still holds `written`: a copy that appeared after
/// the failure belongs to someone else and is left alone. The write is read back once.
pub(crate) fn put_back(saved: &Saved, written: &str) -> Result<(), RestoreError> {
    open().map_err(|_| RestoreError::Failed)?;
    let result = (|| {
        if !empty_or_ours(&formats(), read_unicode_text().ok().as_deref(), written) {
            return Err(RestoreError::Changed);
        }
        write_back(saved)
    })();
    close();
    result
}

/// Whether the clipboard is empty (our `EmptyClipboard` left nothing) or still holds the text
/// this call wrote, the only states in which putting the original back cannot destroy a newer
/// copy.
fn empty_or_ours(formats: &[u32], current: Option<&str>, written: &str) -> bool {
    formats.is_empty() || ours(current, written)
}

/// Whether the clipboard still holds exactly `written`, checked immediately before the paste
/// chord: a copy made after the write would be pasted in place of the text. `None` means the
/// clipboard could not be opened or read, so the check reached no answer.
pub(crate) fn holds(written: &str) -> Option<bool> {
    open().ok()?;
    let held = ours(read_unicode_text().ok().as_deref(), written);
    close();
    Some(held)
}

/// Whether the open clipboard still holds exactly what `save` captured.
fn still_saved(saved: &Saved) -> bool {
    match saved {
        Saved::Empty => formats().is_empty(),
        Saved::Text(text) => ours(read_unicode_text().ok().as_deref(), text),
    }
}

/// Write `saved` into the open clipboard and verify it once.
fn write_back(saved: &Saved) -> Result<(), RestoreError> {
    match saved {
        Saved::Text(text) => {
            empty().map_err(|_| RestoreError::Failed)?;
            put_text(text).map_err(|_| RestoreError::Failed)?;
        }
        Saved::Empty => empty().map_err(|_| RestoreError::Failed)?,
    }
    let restored = match saved {
        Saved::Text(text) => ours(read_unicode_text().ok().as_deref(), text),
        Saved::Empty => formats().is_empty(),
    };
    if restored {
        Ok(())
    } else {
        Err(RestoreError::Failed)
    }
}

fn open() -> Result<(), String> {
    // SAFETY: opens the clipboard for this process; a window owner is not needed because no
    // prompt is shown.
    unsafe { OpenClipboard(None) }
        .map_err(|error| format!("the clipboard could not be opened: {error}"))
}

fn close() {
    // SAFETY: closes the clipboard this process opened; failure leaves it open to the next owner
    // only through the system's own timeout, so there is nothing to retry here.
    let _ = unsafe { CloseClipboard() };
}

/// Every format the open clipboard holds, in the system's enumeration order.
fn formats() -> Vec<u32> {
    let mut formats = Vec::new();
    let mut next = 0;
    loop {
        // SAFETY: enumerates the clipboard opened by this process; 0 starts the walk and a 0
        // return ends it.
        let format = unsafe { EnumClipboardFormats(next) };
        if format == 0 {
            return formats;
        }
        formats.push(format);
        next = format;
    }
}

/// The clipboard's Unicode text, or an error when it is unreadable.
fn read_unicode_text() -> Result<String, SaveError> {
    // SAFETY: reads data from the clipboard this process opened; the handle it returns is owned
    // by the clipboard, so it is locked and read but never freed here.
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }.map_err(|error| {
        SaveError::Unavailable(format!("the clipboard text could not be read: {error}"))
    })?;
    let global = HGLOBAL(handle.0);
    // SAFETY: locks the clipboard's global handle for the duration of the read.
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        return Err(SaveError::Unavailable(
            "the clipboard text could not be locked".into(),
        ));
    }
    // SAFETY: a non-null lock of a live global handle; its size is the readable bound, and a
    // text handle is NUL-terminated inside it.
    let units = unsafe {
        std::slice::from_raw_parts(
            pointer.cast::<u16>(),
            GlobalSize(global) / std::mem::size_of::<u16>(),
        )
    };
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]);
    // SAFETY: unlocks the handle locked above; pointer is no longer used.
    let _ = unsafe { GlobalUnlock(global) };
    Ok(text)
}

/// Put `text` in the open, already empty clipboard as `CF_UNICODETEXT`.
fn put_text(text: &str) -> Result<(), String> {
    let units = utf16_with_nul(text);
    let bytes = units.len() * std::mem::size_of::<u16>();
    // SAFETY: allocates a movable global block for the system to own after SetClipboardData.
    let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
        .map_err(|error| format!("the clipboard text could not be allocated: {error}"))?;
    // SAFETY: locks the block just allocated.
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        // SAFETY: frees the block nothing else holds, since the lock failed.
        let _ = unsafe { windows::Win32::Foundation::GlobalFree(Some(HGLOBAL(global.0))) };
        return Err("the clipboard text could not be written".into());
    }
    // SAFETY: the block holds `bytes`, and `units` is exactly that many bytes.
    unsafe { std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len()) };
    // SAFETY: unlocks the block; the pointer is no longer used.
    let _ = unsafe { GlobalUnlock(global) };
    // SAFETY: hands the block to the clipboard with the Unicode text format; on success the
    // system owns it. A failure leaves ownership with this call, so the block is freed.
    match unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(global.0))) } {
        Ok(_) => Ok(()),
        Err(error) => {
            // SAFETY: the block was not transferred, so freeing it here is the only owner.
            let _ = unsafe { windows::Win32::Foundation::GlobalFree(Some(HGLOBAL(global.0))) };
            Err(format!("the clipboard text could not be set: {error}"))
        }
    }
}

fn empty() -> Result<(), String> {
    // SAFETY: empties the clipboard this process opened and owns.
    unsafe { EmptyClipboard() }
        .map_err(|error| format!("the clipboard could not be emptied: {error}"))
}

/// UTF-16 code units with the terminating NUL the clipboard format expects.
fn utf16_with_nul(text: &str) -> Vec<u16> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nul_in_the_text_is_refused_before_the_clipboard_is_opened() {
        // The check runs before `open`, so this test needs no live clipboard.
        assert!(matches!(
            write(&Saved::Empty, "a\0b"),
            Err(WriteError::Untouched(_))
        ));
    }

    #[test]
    fn only_text_formats_are_replaced() {
        assert!(text_only(&[]));
        assert!(text_only(&[CF_UNICODETEXT.0 as u32, CF_LOCALE.0 as u32]));
        assert!(text_only(&[CF_UNICODETEXT.0 as u32, CF_TEXT.0 as u32]));
        // A browser copy carries text and markup; the markup would be lost.
        assert!(!text_only(&[CF_UNICODETEXT.0 as u32, 49161]));
        // Files are never replaced by text.
        assert!(!text_only(&[15]));
    }

    #[test]
    fn a_restore_requires_the_clipboard_still_to_hold_what_was_written() {
        assert!(ours(Some("typed"), "typed"));
        assert!(!ours(Some("other"), "typed"));
        assert!(!ours(None, "typed"));
    }

    #[test]
    fn a_failed_write_puts_the_original_back_only_into_an_empty_or_ours_clipboard() {
        // Our EmptyClipboard left nothing behind.
        assert!(empty_or_ours(&[], None, "typed"));
        // The write landed, so a restore replaces our own text.
        assert!(empty_or_ours(
            &[CF_UNICODETEXT.0 as u32],
            Some("typed"),
            "typed"
        ));
        // Another program replaced the clipboard after the failure: leave it alone.
        assert!(!empty_or_ours(
            &[CF_UNICODETEXT.0 as u32],
            Some("newer"),
            "typed"
        ));
        assert!(!empty_or_ours(&[CF_UNICODETEXT.0 as u32], None, "typed"));
    }

    #[test]
    fn text_is_encoded_with_a_terminating_nul() {
        let units = utf16_with_nul("a😀");
        assert_eq!(units, vec![0x61, 0xD83D, 0xDE00, 0]);
    }

    #[test]
    fn non_bmp_text_round_trips_through_utf16() {
        let text = "paste 😀 é";
        let units = utf16_with_nul(text);
        let decoded = String::from_utf16_lossy(&units[..units.len() - 1]);
        assert_eq!(decoded, text);
    }
}
