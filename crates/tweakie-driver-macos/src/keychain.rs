//! Generic-password Keychain items under [`SECRET_SERVICE`]. Port of
//! `Sources/TweakieCore/Support/Keychain.swift`, so secrets saved by the Swift app are read here.

use security_framework::base::Error;
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use tweakie_driver::{DriverError, Result, SECRET_SERVICE};

/// errSecItemNotFound.
const ITEM_NOT_FOUND: i32 = -25300;

pub fn get(account: &str) -> Result<Option<String>> {
    match get_generic_password(SECRET_SERVICE, account) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| os("secret_get", "stored secret is not UTF-8")),
        Err(e) if e.code() == ITEM_NOT_FOUND => Ok(None),
        Err(e) => Err(keychain_error("secret_get", &e)),
    }
}

pub fn set(account: &str, value: &str) -> Result<()> {
    set_generic_password(SECRET_SERVICE, account, value.as_bytes())
        .map_err(|e| keychain_error("secret_set", &e))
}

pub fn delete(account: &str) -> Result<()> {
    match delete_generic_password(SECRET_SERVICE, account) {
        Err(e) if e.code() != ITEM_NOT_FOUND => Err(keychain_error("secret_delete", &e)),
        _ => Ok(()),
    }
}

fn keychain_error(operation: &'static str, e: &Error) -> DriverError {
    os(
        operation,
        &e.message()
            .unwrap_or_else(|| format!("Keychain error {}", e.code())),
    )
}

fn os(operation: &'static str, message: &str) -> DriverError {
    DriverError::Os {
        operation,
        message: message.into(),
    }
}
