//! Writing one user-chosen piece of text to the system clipboard. Only the draft card's copy
//! button calls this; there is no read path and no automatic write.

use contracts::MAX_DRAFT_CHARS;

/// The command's whole validation: a draft body and nothing else. The card sends its body, never
/// the commentary or metadata, and a body beyond the tray's cap is a caller bug rather than text
/// to paste.
fn check_body(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("there is nothing to copy".into());
    }
    if text.chars().count() > MAX_DRAFT_CHARS + 1 {
        return Err("the text is not a draft body".into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn write(text: &str) -> Result<(), String> {
    use std::time::Duration;

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    check_body(text)?;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();

    // Another app may hold the clipboard open for a moment; retry briefly, then report the
    // failure instead of pretending the copy succeeded.
    let mut opened = false;
    for _ in 0..10 {
        // SAFETY: no window owns the clipboard, and `CloseClipboard` runs on every exit below.
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !opened {
        return Err("the clipboard is busy".into());
    }
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            // SAFETY: balanced with the `OpenClipboard` above.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    let _close = Close;

    // SAFETY: the block owns one moveable allocation; the clipboard takes it only when
    // `SetClipboardData` succeeds, and the error path frees it. Allocating before clearing means
    // an allocation failure leaves the user's contents intact; a failure after `EmptyClipboard`
    // cannot restore them, because Windows offers no atomic replace and the cleared state is
    // visible once the clipboard is unlocked.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes)
            .map_err(|error| format!("could not allocate clipboard memory: {error}"))?;
        let pointer = GlobalLock(handle) as *mut u16;
        if pointer.is_null() {
            let _ = GlobalFree(Some(handle));
            return Err("could not lock clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), pointer, wide.len());
        let _ = GlobalUnlock(handle);
        if let Err(error) = EmptyClipboard() {
            let _ = GlobalFree(Some(handle));
            return Err(format!("could not clear the clipboard: {error}"));
        }
        let handle: HANDLE = HANDLE(handle.0);
        if let Err(error) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(handle)) {
            let _ = GlobalFree(Some(HGLOBAL(handle.0)));
            return Err(format!(
                "could not write the clipboard and its previous contents were cleared: {error}"
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn write(text: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    check_body(text)?;
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not open the clipboard: {error}"))?;
    let Some(mut stdin) = child.stdin.take() else {
        reap(&mut child);
        return Err("could not open the clipboard".into());
    };
    if let Err(error) = stdin.write_all(text.as_bytes()) {
        // `pbcopy` may have exited early; an unreaped child stays a zombie in a tray app that
        // copies many times. Close the pipe, then reap it.
        drop(stdin);
        reap(&mut child);
        return Err(format!("could not write the clipboard: {error}"));
    }
    drop(stdin);
    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err("could not write the clipboard".into()),
        Err(error) => {
            reap(&mut child);
            Err(format!("could not write the clipboard: {error}"))
        }
    }
}

#[cfg(target_os = "macos")]
fn reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn write(text: &str) -> Result<(), String> {
    check_body(text)?;
    Err("copying to the clipboard is not supported on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bounded_non_empty_body_is_copyable() {
        assert!(check_body("Thanks, that works.").is_ok());
        assert!(check_body(" \n ").is_err(), "a blank body is not a draft");
        assert!(
            check_body(&"字".repeat(MAX_DRAFT_CHARS + 2)).is_err(),
            "a paste larger than a draft body is refused"
        );
    }
}
