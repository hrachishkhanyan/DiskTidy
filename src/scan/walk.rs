//! Parallel directory walk. Every folder is listed by its own task on the rayon
//! thread pool. On Windows the size, time and attributes come straight from the
//! directory listing (FindFirstFile data), so no extra call is made per file.

use super::Progress;
use crate::model::{NO_PARENT, Store, flag};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn walk(root: &str, progress: &Progress, cancel: &AtomicBool) -> Store {
    let mut store = Store::with_capacity(1 << 16);
    let root_meta = fs::metadata(root).ok();
    let mtime = root_meta.as_ref().map(meta_mtime).unwrap_or(0);
    store.push(NO_PARENT, root, 0, mtime, flag::DIR);
    let shared = Mutex::new(store);
    rayon::scope(|s| {
        list_dir(s, PathBuf::from(root), 0, &shared, progress, cancel);
    });
    shared.into_inner().unwrap()
}

struct Entry {
    name: String,
    size: u64,
    mtime: i64,
    flags: u16,
}

fn list_dir<'s>(
    scope: &rayon::Scope<'s>,
    dir: PathBuf,
    dir_idx: u32,
    shared: &'s Mutex<Store>,
    progress: &'s Progress,
    cancel: &'s AtomicBool,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => {
            progress.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let mut entries = Vec::new();
    for e in rd {
        let Ok(e) = e else {
            progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let Ok(md) = e.metadata() else {
            progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        let flags = meta_flags(&md, &name);
        entries.push(Entry {
            size: if flags & flag::DIR != 0 { 0 } else { md.len() },
            mtime: meta_mtime(&md),
            name,
            flags,
        });
    }
    progress.items.fetch_add(entries.len() as u64, Ordering::Relaxed);

    let mut subdirs = Vec::new();
    {
        let mut st = shared.lock().unwrap();
        for e in &entries {
            let idx = st.push(dir_idx, &e.name, e.size, e.mtime, e.flags);
            if e.flags & flag::DIR != 0 && e.flags & flag::REPARSE == 0 {
                subdirs.push((idx, e.name.clone()));
            }
        }
    }
    for (idx, name) in subdirs {
        if skip_special_dir(&dir, &name) {
            continue;
        }
        let path = dir.join(&name);
        scope.spawn(move |s| list_dir(s, path, idx, shared, progress, cancel));
    }
}

#[cfg(windows)]
fn meta_flags(md: &fs::Metadata, _name: &str) -> u16 {
    use std::os::windows::fs::MetadataExt;
    let mut f = crate::model::flags_from_win_attrs(md.file_attributes());
    // `is_symlink` is true for symlinks and junctions alike.
    if md.file_type().is_symlink() {
        f |= flag::REPARSE;
    }
    f
}

#[cfg(windows)]
fn meta_mtime(md: &fs::Metadata) -> i64 {
    use std::os::windows::fs::MetadataExt;
    crate::model::filetime_to_unix(md.last_write_time())
}

#[cfg(unix)]
fn meta_flags(md: &fs::Metadata, name: &str) -> u16 {
    use std::os::unix::fs::MetadataExt;
    let ft = md.file_type();
    let mut f = 0;
    if ft.is_dir() {
        f |= flag::DIR;
    }
    if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
        f |= flag::REPARSE;
    }
    if name.starts_with('.') {
        f |= flag::HIDDEN;
    }
    if ft.is_file() && md.nlink() > 1 {
        f |= flag::HARDLINK;
    }
    if md.permissions().readonly() {
        f |= flag::READONLY;
    }
    f
}

#[cfg(unix)]
fn meta_mtime(md: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    md.mtime()
}

/// Virtual file systems on Linux (only matters when testing there).
fn skip_special_dir(parent: &std::path::Path, name: &str) -> bool {
    cfg!(unix) && parent == std::path::Path::new("/") && matches!(name, "proc" | "sys" | "dev" | "run")
}
