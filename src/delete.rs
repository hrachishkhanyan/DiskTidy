//! Removing the items the user ticked: to the Recycle Bin by default, or
//! permanently when the user asked for that. Every path is checked again right
//! before removal, so a system folder can never be removed even if it somehow
//! ended up in the list.

use crate::scan::Progress;
use std::fs;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Item {
    pub cand: usize,
    pub path: String,
    pub is_dir: bool,
}

pub fn run(
    items: &[Item],
    permanent: bool,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Vec<(usize, Result<(), String>)> {
    progress.set_phase(if permanent {
        "Deleting permanently"
    } else {
        "Moving to Recycle Bin"
    });
    progress.total.store(items.len() as u64, Ordering::Relaxed);
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let r = guard(&it.path, it.is_dir).and_then(|_| {
            if permanent {
                remove_permanently(&it.path, it.is_dir)
            } else {
                recycle(&it.path)
            }
        });
        out.push((it.cand, r));
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    out
}

/// Refuses drive roots, very short paths and the system folders.
pub fn guard(path: &str, is_dir: bool) -> Result<(), String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err("not an absolute path".into());
    }
    let depth = p.components().filter(|c| matches!(c, Component::Normal(_))).count();
    if depth == 0 || (depth == 1 && is_dir) {
        return Err("refusing to remove a drive root or top-level folder".into());
    }
    let lower = path.to_lowercase().replace('/', "\\");
    for var in [
        "SystemRoot",
        "windir",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if let Ok(v) = std::env::var(var) {
            let v = v.to_lowercase().trim_end_matches('\\').to_string();
            if !v.is_empty() && (lower == v || lower.starts_with(&format!("{v}\\"))) {
                return Err("refusing to touch a system folder".into());
            }
        }
    }
    if fs::symlink_metadata(p).is_err() {
        return Err("no longer exists".into());
    }
    Ok(())
}

fn clear_readonly(p: &Path) {
    if let Ok(md) = fs::symlink_metadata(p) {
        let mut perm = md.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

fn remove_permanently(path: &str, is_dir: bool) -> Result<(), String> {
    let p = Path::new(path);
    if !is_dir {
        clear_readonly(p);
        return fs::remove_file(p).map_err(|e| e.to_string());
    }
    // std's remove_dir_all does not follow symlinks or junctions.
    if fs::remove_dir_all(p).is_ok() {
        return Ok(());
    }
    let failed = remove_tree_best_effort(p);
    if p.exists() {
        Err(format!(
            "{failed} item(s) inside could not be removed (in use or access denied)"
        ))
    } else {
        Ok(())
    }
}

/// Removes what it can and returns how many entries could not be removed.
fn remove_tree_best_effort(dir: &Path) -> usize {
    let mut failed = 0;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else {
                failed += 1;
                continue;
            };
            if ft.is_dir() && !ft.is_symlink() {
                failed += remove_tree_best_effort(&p);
            } else {
                clear_readonly(&p);
                // Directory symlinks and junctions are removed with remove_dir on Windows.
                if fs::remove_file(&p).is_err() && fs::remove_dir(&p).is_err() {
                    failed += 1;
                }
            }
        }
    }
    clear_readonly(dir);
    if fs::remove_dir(dir).is_err() {
        failed += 1;
    }
    failed
}

#[cfg(windows)]
fn recycle(path: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::*;
    // SHFileOperation wants a double-NUL-terminated list.
    let from: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        // WANTNUKEWARNING: if an item is too big for the Recycle Bin, Windows asks
        // before deleting it permanently instead of doing so silently.
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted != 0 {
        return Err("skipped (cancelled in the Windows prompt)".into());
    }
    if rc != 0 {
        return Err(format!("Windows could not move it to the Recycle Bin (code {rc:#x})"));
    }
    if Path::new(path).exists() {
        return Err("still exists after moving to the Recycle Bin".into());
    }
    Ok(())
}

/// Linux (for testing): freedesktop.org trash in ~/.local/share/Trash.
#[cfg(not(windows))]
fn recycle(path: &str) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|e| e.to_string())?;
    let trash = Path::new(&home).join(".local/share/Trash");
    fs::create_dir_all(trash.join("files")).map_err(|e| e.to_string())?;
    fs::create_dir_all(trash.join("info")).map_err(|e| e.to_string())?;
    let name = Path::new(path)
        .file_name()
        .ok_or("no file name")?
        .to_string_lossy()
        .into_owned();
    let mut target = name.clone();
    let mut n = 1;
    while trash.join("files").join(&target).exists() {
        n += 1;
        target = format!("{name}.{n}");
    }
    fs::write(
        trash.join("info").join(format!("{target}.trashinfo")),
        format!("[Trash Info]\nPath={path}\n"),
    )
    .map_err(|e| e.to_string())?;
    fs::rename(path, trash.join("files").join(&target)).map_err(|e| e.to_string())
}
