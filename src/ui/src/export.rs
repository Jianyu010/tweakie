//! Where the Diagnostics page's evaluation exports are written (#534): the default
//! `Tweakie` folder inside the user's download folder, or one the user chose. Every export
//! gets a timestamped name, and a chosen folder is never created or silently replaced.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Local;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::i18n::{fill, tr};
use crate::settings::Settings;

/// The export folder shown in Settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportDirView {
    /// `None` when nothing is chosen and the OS reports no download folder to default to.
    pub dir: Option<String>,
    /// True while the folder is the built-in default rather than a saved choice.
    pub is_default: bool,
    /// False when a saved folder is missing now; an export then fails without falling back.
    pub exists: bool,
}

/// The folder the next export writes to.
pub struct ExportDir {
    path: PathBuf,
    is_default: bool,
}

/// The folder exports use now. A saved choice is reported even when it has disappeared, so
/// Settings can show why the next export will fail; only a missing default is a hard error.
pub fn resolve(app: &AppHandle, settings: &Settings) -> Result<ExportDir, String> {
    match configured(settings) {
        Some(dir) => {
            let path = std::path::absolute(Path::new(dir)).map_err(|error| {
                fill(
                    &tr(
                        "error.export-path",
                        "Could not resolve the export folder {path}: {error}.",
                    ),
                    &[("path", dir), ("error", &error.to_string())],
                )
            })?;
            Ok(ExportDir {
                path,
                is_default: false,
            })
        }
        None => Ok(ExportDir {
            path: default_dir(app)?,
            is_default: true,
        }),
    }
}

pub fn view(app: &AppHandle, settings: &Settings) -> ExportDirView {
    match resolve(app, settings) {
        Ok(dir) => ExportDirView {
            dir: Some(display(&dir.path)),
            is_default: dir.is_default,
            exists: dir.path.is_dir(),
        },
        Err(_) => ExportDirView {
            dir: None,
            is_default: configured(settings).is_none(),
            exists: false,
        },
    }
}

/// Writes one export into the configured folder. The default folder is created on demand; a
/// chosen folder that disappeared is an error rather than a fallback to somewhere else. The
/// name carries a timestamp, and a same-second repeat gains a suffix so exports never overwrite
/// each other. A failed write removes its partial file.
pub fn write(dir: &ExportDir, stem: &str, text: &str) -> Result<PathBuf, String> {
    if dir.is_default {
        std::fs::create_dir_all(&dir.path).map_err(|error| write_error(&dir.path, &error))?;
    } else if !dir.path.is_dir() {
        return Err(missing_error(&dir.path));
    }
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    for attempt in 0..100u32 {
        let name = if attempt == 0 {
            format!("{stem}-{stamp}.jsonl")
        } else {
            format!("{stem}-{stamp}-{}.jsonl", attempt + 1)
        };
        let path = dir.path.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let written = file
                    .write_all(text.as_bytes())
                    .and_then(|()| file.sync_all());
                if let Err(error) = written {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(write_error(&dir.path, &error));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(write_error(&dir.path, &error)),
        }
    }
    Err(fill(
        &tr(
            "error.export-name",
            "Could not find an unused file name in {dir}.",
        ),
        &[("dir", &display(&dir.path))],
    ))
}

/// Opens the native folder picker. `None` means the user cancelled. The caller validates and
/// saves the choice; cancelling changes nothing.
pub fn pick_directory() -> Result<Option<PathBuf>, String> {
    pick_directory_impl().map_err(|error| {
        fill(
            &tr(
                "error.export-picker",
                "Could not open the folder picker: {error}.",
            ),
            &[("error", &error)],
        )
    })
}

/// Reveals the folder holding the last export. The file must still exist, so the button cannot
/// be used to open an arbitrary path the page never wrote.
pub fn reveal(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(fill(
            &tr(
                "error.export-file-missing",
                "The exported file is no longer there: {path}.",
            ),
            &[("path", &display(path))],
        ));
    }
    let dir = path.parent().ok_or_else(|| {
        fill(
            &tr(
                "error.export-file-missing",
                "The exported file is no longer there: {path}.",
            ),
            &[("path", &display(path))],
        )
    })?;
    reveal_dir(dir)
}

/// The saved folder, or `None` when it is absent or hand-edited to blank (treated as default).
fn configured(settings: &Settings) -> Option<&str> {
    settings
        .export_dir
        .as_deref()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
}

fn default_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let paths = app.path();
    let base = paths
        .download_dir()
        .or_else(|_| paths.home_dir())
        .map_err(|error| {
            fill(
                &tr(
                    "error.export-default-dir",
                    "Could not find a download folder to export to: {error}.",
                ),
                &[("error", &error.to_string())],
            )
        })?;
    Ok(base.join("Tweakie"))
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn missing_error(path: &Path) -> String {
    fill(
        &tr(
            "error.export-dir-missing",
            "The export folder does not exist: {path}. Choose another export location or restore the default.",
        ),
        &[("path", &display(path))],
    )
}

fn write_error(dir: &Path, error: &dyn std::fmt::Display) -> String {
    fill(
        &tr(
            "error.export-write",
            "Could not write the export file in {dir}: {error}.",
        ),
        &[("dir", &display(dir)), ("error", &error.to_string())],
    )
}

#[cfg(target_os = "windows")]
fn pick_directory_impl() -> Result<Option<PathBuf>, String> {
    let title = tr(
        "settings.diagnostics.eval.choose-title",
        "Choose the export folder",
    );
    // A fresh thread can own its COM apartment; the shell dialog wants STA, and the caller's
    // thread may already be MTA. The dialog is modal for the whole join.
    std::thread::spawn(move || pick_directory_windows(&title))
        .join()
        .map_err(|_| {
            tr(
                "error.export-picker-stopped",
                "The folder picker stopped unexpectedly.",
            )
        })?
}

#[cfg(target_os = "windows")]
fn pick_directory_windows(title: &str) -> Result<Option<PathBuf>, String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileDialog, SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, HSTRING};

    // `ERROR_CANCELLED` as the HRESULT the shell returns for a dismissed dialog.
    const CANCELLED: HRESULT = HRESULT(0x8007_04C7u32 as i32);

    // SAFETY: this worker owns a fresh thread and balances the call below.
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if initialized.is_err() {
        return Err(format!("CoInitializeEx failed: {initialized:?}"));
    }
    let result = (|| {
        // SAFETY: the dialog is an in-process COM class; `None` asks for a local instance.
        let dialog: IFileDialog = unsafe {
            CoCreateInstance(
                &FileOpenDialog,
                None::<&windows::core::IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(|error| error.to_string())?;
        // SAFETY: every call goes through the interface the instance above returned.
        unsafe {
            dialog
                .SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
                .map_err(|error| error.to_string())?;
            dialog
                .SetTitle(&HSTRING::from(title))
                .map_err(|error| error.to_string())?;
            if let Err(error) = dialog.Show(None) {
                return if error.code() == CANCELLED {
                    Ok(None)
                } else {
                    Err(error.to_string())
                };
            }
            let item = dialog.GetResult().map_err(|error| error.to_string())?;
            let name = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|error| error.to_string())?;
            let text = name.to_string();
            // SAFETY: the buffer is owned by the shell allocator; free it once it is copied.
            CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
            let text = text.map_err(|error| error.to_string())?;
            Ok(Some(PathBuf::from(text)))
        }
    })();
    // SAFETY: balances the successful CoInitializeEx above.
    unsafe { CoUninitialize() };
    result
}

#[cfg(target_os = "macos")]
fn pick_directory_impl() -> Result<Option<PathBuf>, String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::NSString;

    // The Settings command runs on the main thread, which `NSOpenPanel` requires.
    let Some(mtm) = MainThreadMarker::new() else {
        return Err("the folder picker must run on the main thread".into());
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(false);
    panel.setCanCreateDirectories(true);
    let title = tr(
        "settings.diagnostics.eval.choose-title",
        "Choose the export folder",
    );
    panel.setMessage(Some(&NSString::from_str(&title)));
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    let Some(url) = panel.URL() else {
        return Ok(None);
    };
    let Some(path) = url.path() else {
        return Err("the chosen folder has no file path".into());
    };
    Ok(Some(PathBuf::from(path.to_string())))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn pick_directory_impl() -> Result<Option<PathBuf>, String> {
    Err(tr(
        "error.export-picker-unsupported",
        "Choosing a folder is not supported on this platform.",
    ))
}

#[cfg(target_os = "windows")]
fn reveal_dir(dir: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::HSTRING;

    // ShellExecute takes the folder as a parameter, so a name with `&`, `%` or quotes is data
    // rather than something `cmd /C` would re-parse (#539 F1).
    let wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    let target = HSTRING::from_wide(&wide);
    let operation = HSTRING::from("open");
    // SAFETY: both strings outlive the call; no shell command line is built.
    let result = unsafe { ShellExecuteW(None, &operation, &target, None, None, SW_SHOWNORMAL) };
    // ShellExecute reports success as a value above 32; anything else is an error code.
    let code = result.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(open_error(&code.to_string()))
    }
}

#[cfg(target_os = "macos")]
fn reveal_dir(dir: &Path) -> Result<(), String> {
    let status = std::process::Command::new("open")
        .arg(dir)
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(open_error(&status.to_string()))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn reveal_dir(_dir: &Path) -> Result<(), String> {
    Err(tr(
        "error.open-export-folder-unsupported",
        "Opening the export folder is not supported on this platform.",
    ))
}

fn open_error(status: &str) -> String {
    fill(
        &tr(
            "error.open-export-folder",
            "The system could not open the export folder ({status}).",
        ),
        &[("status", status)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tweakie-export-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn two_exports_in_one_second_are_two_files() {
        let dir = sandbox("unique");
        let export = ExportDir {
            path: dir.clone(),
            is_default: true,
        };
        let first = write(&export, "tweakie-look-timeline", "a\n").unwrap();
        let second = write(&export, "tweakie-look-timeline", "b\n").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "b\n");
        let name = first.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("tweakie-look-timeline-"), "{name}");
        assert_eq!(first.extension().unwrap(), "jsonl");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_folder_is_created_and_a_saved_folder_is_not() {
        let root = sandbox("create");
        let default = ExportDir {
            path: root.join("Tweakie"),
            is_default: true,
        };
        let saved = write(&default, "word-loop", "{}\n").unwrap();
        assert!(saved.is_file());

        let missing = ExportDir {
            path: root.join("gone"),
            is_default: false,
        };
        let error = write(&missing, "word-loop", "{}\n").unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
        assert!(
            !missing.path.exists(),
            "a saved folder must not be created silently"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_in_the_destination_stops_the_write_without_overwriting_it() {
        let root = sandbox("blocked");
        std::fs::create_dir_all(&root).unwrap();
        // A file where the folder should be must fail without touching the file's contents.
        let export = ExportDir {
            path: root.join("not-a-folder"),
            is_default: true,
        };
        std::fs::write(&export.path, "keep").unwrap();
        let error = write(&export, "word-loop", "{}\n").unwrap_err();
        assert!(error.contains("Could not write the export file"), "{error}");
        assert_eq!(std::fs::read_to_string(&export.path).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&root);
    }
}
