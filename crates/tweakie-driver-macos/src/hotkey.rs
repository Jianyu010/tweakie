//! System-wide hotkeys via Carbon's RegisterEventHotKey (needs no Accessibility permission).
//! Port of `Sources/Tweakie/HotKey.swift`.
//!
//! Carbon delivers hotkey events to the application event target on the main thread, so
//! registration runs there (inline when called from it, else dispatched and waited for; the
//! host app must be running its main run loop). Presses are forwarded to a driver-owned
//! thread, so `on_press` never runs on, or blocks, the main thread.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};

use tweakie_driver::{DriverError, HotKey, HotKeyCallback, HotKeyId, Key, Modifiers, Result};

type OSStatus = i32;
type EventTargetRef = *mut c_void;
type EventRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventHandlerUPP = extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

#[repr(C)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Default)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        target: EventTargetRef,
        handler: EventHandlerUPP,
        num_types: usize,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyID,
        target: EventTargetRef,
        options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(hotkey: EventHotKeyRef) -> OSStatus;
    fn GetEventParameter(
        event: EventRef,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        buffer_size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> OSStatus;
}

const NO_ERR: OSStatus = 0;
const EVENT_HOT_KEY_EXISTS_ERR: OSStatus = -9878;
const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
/// 'TWKY', as in the Swift app.
const SIGNATURE: u32 = u32::from_be_bytes(*b"TWKY");

const CMD_KEY: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION_KEY: u32 = 1 << 11;
const CONTROL_KEY: u32 = 1 << 12;

struct Registered {
    /// `EventHotKeyRef`, stored as an address so the map is `Send`.
    carbon_ref: usize,
    on_press: HotKeyCallback,
}

fn registry() -> &'static Mutex<HashMap<u32, Registered>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u32, Registered>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// The driver-owned thread `on_press` callbacks run on.
fn presses() -> &'static Mutex<mpsc::Sender<HotKeyCallback>> {
    static SENDER: OnceLock<Mutex<mpsc::Sender<HotKeyCallback>>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<HotKeyCallback>();
        std::thread::Builder::new()
            .name("tweakie-hotkey".into())
            .spawn(move || {
                for on_press in rx {
                    on_press();
                }
            })
            .expect("spawn hotkey thread");
        Mutex::new(tx)
    })
}

extern "C" fn on_hotkey(_: EventHandlerCallRef, event: EventRef, _: *mut c_void) -> OSStatus {
    let mut id = EventHotKeyID::default();
    // SAFETY: `id` is a valid buffer of the requested type and size.
    let status = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            std::ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>(),
            std::ptr::null_mut(),
            (&raw mut id).cast(),
        )
    };
    if status != NO_ERR || id.signature != SIGNATURE {
        return status;
    }
    let callback = registry()
        .lock()
        .ok()
        .and_then(|r| r.get(&id.id).map(|h| h.on_press.clone()));
    if let (Some(callback), Ok(tx)) = (callback, presses().lock()) {
        let _ = tx.send(callback);
    }
    NO_ERR
}

/// Installs the application-level handler once. Main thread only.
fn install_handler() -> Result<()> {
    static INSTALLED: OnceLock<OSStatus> = OnceLock::new();
    let status = *INSTALLED.get_or_init(|| {
        let spec = EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        };
        let mut handler: EventHandlerRef = std::ptr::null_mut();
        // SAFETY: valid spec list of one; the handler lives for the whole process.
        unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                on_hotkey,
                1,
                &spec,
                std::ptr::null_mut(),
                &mut handler,
            )
        }
    });
    if status == NO_ERR {
        Ok(())
    } else {
        Err(os(status))
    }
}

pub fn register(hotkey: HotKey, on_press: HotKeyCallback) -> Result<HotKeyId> {
    let key_code = key_code(hotkey.key).ok_or_else(|| DriverError::Os {
        operation: "register_hotkey",
        message: format!("{hotkey} has no macOS key code"),
    })?;
    let modifiers = carbon_modifiers(hotkey.modifiers);
    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    let carbon_ref = dispatch2::run_on_main(move |_| -> Result<usize> {
        install_handler()?;
        let mut carbon_ref: EventHotKeyRef = std::ptr::null_mut();
        // SAFETY: valid out-pointer; main thread as Carbon requires.
        let status = unsafe {
            RegisterEventHotKey(
                key_code,
                modifiers,
                EventHotKeyID {
                    signature: SIGNATURE,
                    id,
                },
                GetApplicationEventTarget(),
                0,
                &mut carbon_ref,
            )
        };
        match status {
            NO_ERR => Ok(carbon_ref as usize),
            EVENT_HOT_KEY_EXISTS_ERR => Err(DriverError::HotKeyTaken(hotkey)),
            other => Err(os(other)),
        }
    })?;

    registry().lock().unwrap_or_else(|e| e.into_inner()).insert(
        id,
        Registered {
            carbon_ref,
            on_press,
        },
    );
    Ok(HotKeyId(id))
}

pub fn unregister(id: HotKeyId) -> Result<()> {
    let removed = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id.0);
    if let Some(Registered { carbon_ref, .. }) = removed {
        dispatch2::run_on_main(move |_| {
            // SAFETY: a ref returned by RegisterEventHotKey and not yet unregistered.
            unsafe { UnregisterEventHotKey(carbon_ref as EventHotKeyRef) };
        });
    }
    Ok(())
}

fn os(status: OSStatus) -> DriverError {
    DriverError::Os {
        operation: "register_hotkey",
        message: format!("Carbon error {status}"),
    }
}

fn carbon_modifiers(m: Modifiers) -> u32 {
    let mut bits = 0;
    if m.control {
        bits |= CONTROL_KEY;
    }
    if m.alt {
        bits |= OPTION_KEY;
    }
    if m.shift {
        bits |= SHIFT_KEY;
    }
    if m.meta {
        bits |= CMD_KEY;
    }
    bits
}

/// Virtual key codes from `Carbon.HIToolbox/Events.h` (kVK_*), ANSI layout.
pub fn key_code(key: Key) -> Option<u32> {
    Some(match key {
        Key::Letter(c) => match c.to_ascii_uppercase() {
            'A' => 0x00,
            'S' => 0x01,
            'D' => 0x02,
            'F' => 0x03,
            'H' => 0x04,
            'G' => 0x05,
            'Z' => 0x06,
            'X' => 0x07,
            'C' => 0x08,
            'V' => 0x09,
            'B' => 0x0B,
            'Q' => 0x0C,
            'W' => 0x0D,
            'E' => 0x0E,
            'R' => 0x0F,
            'Y' => 0x10,
            'T' => 0x11,
            'O' => 0x1F,
            'U' => 0x20,
            'I' => 0x22,
            'P' => 0x23,
            'L' => 0x25,
            'J' => 0x26,
            'K' => 0x28,
            'N' => 0x2D,
            'M' => 0x2E,
            _ => return None,
        },
        Key::Digit(c) => match c {
            '1' => 0x12,
            '2' => 0x13,
            '3' => 0x14,
            '4' => 0x15,
            '6' => 0x16,
            '5' => 0x17,
            '9' => 0x19,
            '7' => 0x1A,
            '8' => 0x1C,
            '0' => 0x1D,
            _ => return None,
        },
        Key::Enter => 0x24,
        Key::Tab => 0x30,
        Key::Space => 0x31,
        Key::Grave => 0x32,
        Key::Backspace => 0x33,
        Key::Escape => 0x35,
        Key::ArrowLeft => 0x7B,
        Key::ArrowRight => 0x7C,
        Key::ArrowDown => 0x7D,
        Key::ArrowUp => 0x7E,
        Key::F(n) => match n {
            1 => 0x7A,
            2 => 0x78,
            3 => 0x63,
            4 => 0x76,
            5 => 0x60,
            6 => 0x61,
            7 => 0x62,
            8 => 0x64,
            9 => 0x65,
            10 => 0x6D,
            11 => 0x67,
            12 => 0x6F,
            13 => 0x69,
            14 => 0x6B,
            15 => 0x71,
            16 => 0x6A,
            17 => 0x40,
            18 => 0x4F,
            19 => 0x50,
            20 => 0x5A,
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swift_presets_map_to_the_same_codes() {
        // HotKey.swift: kVK_ANSI_T, kVK_ANSI_K, kVK_ANSI_Grave, kVK_Space.
        assert_eq!(key_code(Key::Letter('T')), Some(0x11));
        assert_eq!(key_code(Key::Letter('K')), Some(0x28));
        assert_eq!(key_code(Key::Grave), Some(0x32));
        assert_eq!(key_code(Key::Space), Some(0x31));
        assert_eq!(key_code(Key::F(21)), None);
        // controlKey | optionKey.
        let ctrl_opt = Modifiers {
            control: true,
            alt: true,
            ..Default::default()
        };
        assert_eq!(carbon_modifiers(ctrl_opt), 0x1800);
    }
}
