//! System-wide hotkeys via `RegisterHotKey`.
//!
//! Windows requires `RegisterHotKey` and `UnregisterHotKey` on the same thread, and delivers
//! `WM_HOTKEY` to that thread's message queue. Each registration therefore owns a thread with
//! a hidden message-only window. Registering waits for the thread to report success, and
//! unregistering posts a release message and waits for the chord to be freed, so the app can
//! immediately register a new preset.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use tweakie_driver::{DriverError, HotKey, HotKeyCallback, HotKeyId, Key, Modifiers, Result};
use windows::Win32::Foundation::{
    ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, HWND, LPARAM, WPARAM,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_BACK, VK_DOWN, VK_ESCAPE, VK_F1, VK_LEFT, VK_OEM_3, VK_RETURN, VK_RIGHT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, PostMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_HOTKEY,
};
use windows::core::w;

/// `RegisterHotKey` reserves ids 0x0000..=0xBFFF for applications.
const MAX_ID: u32 = 0xBFFF;
const REGISTER_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
/// Posted to the hotkey thread's window to make it unregister and exit.
const WM_RELEASE: u32 = WM_APP + 1;

/// One hidden window thread per registered chord.
pub(crate) struct Manager {
    registrations: Mutex<HashMap<u32, Registration>>,
    next_id: AtomicU32,
}

struct Registration {
    /// `HWND` as an integer: a raw pointer would make `Registration` neither `Send` nor `Sync`.
    window: isize,
    /// Signalled when the hotkey thread has unregistered the chord and exited.
    released: Receiver<()>,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            registrations: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
        }
    }
}

impl fmt::Debug for Manager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("hotkey::Manager")
            .field("registered", &lock(&self.registrations).len())
            .finish()
    }
}

impl Manager {
    pub(crate) fn register(&self, hotkey: HotKey, on_press: HotKeyCallback) -> Result<HotKeyId> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        if raw > MAX_ID {
            return Err(DriverError::Os {
                operation: "register_hotkey",
                message: "no Windows hotkey ids are left".into(),
            });
        }
        let Some(vk) = virtual_key(hotkey.key) else {
            return Err(DriverError::Os {
                operation: "register_hotkey",
                message: format!("{hotkey} has no Windows virtual-key code"),
            });
        };

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (released_tx, released_rx) = mpsc::channel();
        thread::Builder::new()
            .name("tweakie-hotkey".into())
            .spawn(move || run(raw, hotkey, vk, on_press, ready_tx, released_tx))
            .map_err(|e| DriverError::Os {
                operation: "register_hotkey",
                message: format!("could not start the hotkey thread: {e}"),
            })?;

        match ready_rx.recv_timeout(REGISTER_TIMEOUT) {
            Ok(Ok(window)) => {
                lock(&self.registrations).insert(
                    raw,
                    Registration {
                        window,
                        released: released_rx,
                    },
                );
                Ok(HotKeyId(raw))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(DriverError::Os {
                operation: "register_hotkey",
                message: "timed out while registering the hotkey".into(),
            }),
        }
    }

    pub(crate) fn unregister(&self, id: HotKeyId) -> Result<()> {
        let Some(registration) = lock(&self.registrations).remove(&id.0) else {
            return Ok(());
        };
        let posted = unsafe {
            PostMessageW(
                Some(HWND(registration.window as *mut c_void)),
                WM_RELEASE,
                WPARAM(id.0 as usize),
                LPARAM(0),
            )
        };
        if posted.is_err() {
            // The owning thread has already exited; Windows released its hotkeys with it.
            return Ok(());
        }
        match registration.released.recv_timeout(RELEASE_TIMEOUT) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Ok(()),
            Err(RecvTimeoutError::Timeout) => Err(DriverError::Os {
                operation: "unregister_hotkey",
                message: "timed out while releasing the hotkey".into(),
            }),
        }
    }
}

/// The hotkey thread: create the window, register, pump messages, then release.
fn run(
    raw: u32,
    hotkey: HotKey,
    vk: u32,
    on_press: HotKeyCallback,
    ready: SyncSender<std::result::Result<isize, DriverError>>,
    released: mpsc::Sender<()>,
) {
    let window = match create_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if let Err(error) = unsafe {
        RegisterHotKey(
            Some(window),
            raw as i32,
            modifier_flags(hotkey.modifiers),
            vk,
        )
    } {
        let code = unsafe { GetLastError() };
        let error = if code == ERROR_HOTKEY_ALREADY_REGISTERED {
            DriverError::HotKeyTaken(hotkey)
        } else {
            DriverError::Os {
                operation: "register_hotkey",
                message: format!("RegisterHotKey failed (error {}): {error}", code.0),
            }
        };
        unsafe {
            let _ = DestroyWindow(window);
        }
        let _ = ready.send(Err(error));
        return;
    }
    if ready.send(Ok(window.0 as isize)).is_err() {
        // The caller gave up waiting; release the chord instead of leaving it registered.
        unsafe {
            let _ = UnregisterHotKey(Some(window), raw as i32);
            let _ = DestroyWindow(window);
        }
        return;
    }

    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        match message.message {
            WM_HOTKEY if message.wParam.0 == raw as usize => {
                // A panic must not unwind across the Windows callback boundary.
                let _ = catch_unwind(AssertUnwindSafe(|| on_press()));
            }
            WM_RELEASE => {
                unsafe {
                    let _ = UnregisterHotKey(Some(window), raw as i32);
                    let _ = DestroyWindow(window);
                }
                break;
            }
            _ => unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    }
    let _ = released.send(());
}

/// A hidden, message-only window. `STATIC` is a system class, so no class registration is needed.
fn create_window() -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("Tweakie hotkey"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .map_err(|e| DriverError::Os {
            operation: "register_hotkey",
            message: format!("CreateWindowExW failed: {e}"),
        })
    }
}

fn modifier_flags(modifiers: Modifiers) -> HOT_KEY_MODIFIERS {
    let mut flags = MOD_NOREPEAT;
    if modifiers.control {
        flags |= MOD_CONTROL;
    }
    if modifiers.alt {
        flags |= MOD_ALT;
    }
    if modifiers.shift {
        flags |= MOD_SHIFT;
    }
    if modifiers.meta {
        flags |= MOD_WIN;
    }
    flags
}

fn virtual_key(key: Key) -> Option<u32> {
    Some(match key {
        Key::Letter(c) if c.is_ascii_alphabetic() => u32::from(c.to_ascii_uppercase()),
        Key::Digit(c) if c.is_ascii_digit() => u32::from(c),
        Key::Space => u32::from(VK_SPACE.0),
        Key::Enter => u32::from(VK_RETURN.0),
        Key::Escape => u32::from(VK_ESCAPE.0),
        Key::Tab => u32::from(VK_TAB.0),
        Key::Backspace => u32::from(VK_BACK.0),
        Key::Grave => u32::from(VK_OEM_3.0),
        Key::ArrowUp => u32::from(VK_UP.0),
        Key::ArrowDown => u32::from(VK_DOWN.0),
        Key::ArrowLeft => u32::from(VK_LEFT.0),
        Key::ArrowRight => u32::from(VK_RIGHT.0),
        Key::F(n) if (1..=24).contains(&n) => u32::from(VK_F1.0) + u32::from(n - 1),
        _ => return None,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn maps_modifiers() {
        let flags = modifier_flags(Modifiers {
            control: true,
            alt: true,
            shift: false,
            meta: false,
        });
        assert_eq!(flags & MOD_CONTROL, MOD_CONTROL);
        assert_eq!(flags & MOD_ALT, MOD_ALT);
        assert_eq!(flags & MOD_SHIFT, HOT_KEY_MODIFIERS(0));
        assert_eq!(flags & MOD_WIN, HOT_KEY_MODIFIERS(0));
        assert_eq!(flags & MOD_NOREPEAT, MOD_NOREPEAT);
    }

    #[test]
    fn maps_keys() {
        assert_eq!(virtual_key(Key::Letter('t')), Some(u32::from(b'T')));
        assert_eq!(virtual_key(Key::Letter('7')), None);
        assert_eq!(virtual_key(Key::Digit('7')), Some(u32::from(b'7')));
        assert_eq!(virtual_key(Key::Space), Some(0x20));
        assert_eq!(virtual_key(Key::Enter), Some(0x0D));
        assert_eq!(virtual_key(Key::Escape), Some(0x1B));
        assert_eq!(virtual_key(Key::Tab), Some(0x09));
        assert_eq!(virtual_key(Key::Backspace), Some(0x08));
        assert_eq!(virtual_key(Key::Grave), Some(0xC0));
        assert_eq!(virtual_key(Key::ArrowUp), Some(0x26));
        assert_eq!(virtual_key(Key::ArrowDown), Some(0x28));
        assert_eq!(virtual_key(Key::ArrowLeft), Some(0x25));
        assert_eq!(virtual_key(Key::ArrowRight), Some(0x27));
        assert_eq!(virtual_key(Key::F(1)), Some(0x70));
        assert_eq!(virtual_key(Key::F(24)), Some(0x87));
        assert_eq!(virtual_key(Key::F(0)), None);
        assert_eq!(virtual_key(Key::F(25)), None);
    }

    #[test]
    fn registers_invokes_and_releases() {
        let chord = HotKey {
            key: Key::F(24),
            modifiers: Modifiers {
                control: true,
                alt: true,
                shift: false,
                meta: false,
            },
        };
        let manager = Manager::default();
        let (pressed_tx, pressed_rx) = mpsc::channel();
        let id = manager
            .register(
                chord,
                Arc::new(move || {
                    let _ = pressed_tx.send(());
                }),
            )
            .expect("register Ctrl+Alt+F24");

        let window = lock(&manager.registrations)
            .get(&id.0)
            .expect("registration")
            .window;
        unsafe {
            PostMessageW(
                Some(HWND(window as *mut c_void)),
                WM_HOTKEY,
                WPARAM(id.0 as usize),
                LPARAM(0),
            )
            .expect("post WM_HOTKEY");
        }
        pressed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("callback runs on the hotkey thread");

        manager.unregister(id).expect("unregister");
        // The chord must be free immediately, as it is when Settings changes the preset.
        let id = manager
            .register(chord, Arc::new(|| {}))
            .expect("re-register after release");
        manager.unregister(id).expect("unregister again");
    }
}
