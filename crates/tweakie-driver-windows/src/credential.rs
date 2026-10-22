//! Secrets in Windows Credential Manager (generic credentials).
//!
//! Target names follow the driver contract: `app.tweakie/<account>` (`SECRET_SERVICE`). The
//! value is stored as UTF-8 bytes in the credential blob, local to this machine. Reading a
//! missing account is `Ok(None)`; deleting a missing one succeeds, so callers can be idempotent.

use std::ffi::c_void;

use tweakie_driver::{DriverError, Result, SECRET_SERVICE};
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

/// HRESULT_FROM_WIN32(ERROR_NOT_FOUND), which is what CredReadW/CredDeleteW return for a
/// missing target.
const ERROR_NOT_FOUND_HRESULT: i32 = 0x8007_0490u32 as i32;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn target(account: &str) -> Vec<u16> {
    wide(&format!("{SECRET_SERVICE}/{account}"))
}

fn os_error(operation: &'static str, error: windows::core::Error) -> DriverError {
    DriverError::Os {
        operation,
        message: error.to_string(),
    }
}

fn is_not_found(error: &windows::core::Error) -> bool {
    error.code().0 == ERROR_NOT_FOUND_HRESULT
}

pub(crate) fn get(account: &str) -> Result<Option<String>> {
    let target = target(account);
    let mut credential = std::ptr::null_mut();
    match unsafe {
        CredReadW(
            PCWSTR(target.as_ptr()),
            CRED_TYPE_GENERIC,
            None,
            &mut credential,
        )
    } {
        Ok(()) => {}
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(os_error("secret_get", error)),
    }

    // Copy out before freeing: the CREDENTIALW and its blob belong to the OS.
    let value = unsafe {
        let record = &*credential;
        let size = record.CredentialBlobSize as usize;
        let blob = record.CredentialBlob;
        let result = if size == 0 {
            Ok(String::new())
        } else if blob.is_null() {
            Err(DriverError::Os {
                operation: "secret_get",
                message: "Credential Manager returned an empty blob".into(),
            })
        } else {
            let bytes = std::slice::from_raw_parts(blob, size);
            String::from_utf8(bytes.to_vec()).map_err(|_| DriverError::Os {
                operation: "secret_get",
                message: "The saved secret is not valid UTF-8".into(),
            })
        };
        CredFree(credential as *const c_void);
        result
    };
    value.map(Some)
}

pub(crate) fn set(account: &str, value: &str) -> Result<()> {
    let mut target = target(account);
    let mut user = wide(account);
    let mut blob = value.as_bytes().to_vec();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        UserName: PWSTR(user.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    unsafe { CredWriteW(&credential, 0) }.map_err(|error| os_error("secret_set", error))
}

pub(crate) fn delete(account: &str) -> Result<()> {
    let target = target(account);
    match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(error) if is_not_found(&error) => Ok(()),
        Err(error) => Err(os_error("secret_delete", error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ignored by default: needs a real Windows session and writes one temporary credential.
    /// Run with `cargo test -p tweakie-driver-windows -- --ignored`.
    #[test]
    #[ignore = "writes to the real Windows Credential Manager"]
    fn round_trips_a_secret() {
        let account = format!("selftest-{}", std::process::id());
        delete(&account).unwrap();
        assert_eq!(get(&account).unwrap(), None);

        set(&account, "s3cret").unwrap();
        assert_eq!(get(&account).unwrap().as_deref(), Some("s3cret"));

        set(&account, "changed").unwrap();
        assert_eq!(get(&account).unwrap().as_deref(), Some("changed"));

        delete(&account).unwrap();
        assert_eq!(get(&account).unwrap(), None);
    }
}
