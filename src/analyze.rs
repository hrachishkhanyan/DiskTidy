//! Decides which files and folders to offer for removal, and why.
//!
//! `Context::compute` runs once per scan (folder totals, where each node sits:
//! system area, AppData, Downloads, a cache, a dev project...). `classify` turns
//! that into candidates using the current settings, and is cheap enough to rerun
//! whenever a setting changes.

use crate::model::{NO_PARENT, Store, flag};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cat {
    Large,
    Old,
    Duplicate,
    TempCache,
    OldDownload,
    DevArtifact,
    LogDump,
}

impl Cat {
    pub const ALL: [Cat; 7] = [
        Cat::Large,
        Cat::Old,
        Cat::Duplicate,
        Cat::TempCache,
        Cat::OldDownload,
        Cat::DevArtifact,
        Cat::LogDump,
    ];

    pub fn bit(self) -> u16 {
        1 << self as u16
    }

    pub fn label(self) -> &'static str {
        match self {
            Cat::Large => "Large files",
            Cat::Old => "Old files",
            Cat::Duplicate => "Duplicates",
            Cat::TempCache => "Temp & cache",
            Cat::OldDownload => "Old downloads",
            Cat::DevArtifact => "Dev build folders",
            Cat::LogDump => "Logs & crash dumps",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Cat::Large => "Files above the size limit.",
            Cat::Old => "Files not modified for a long time and above a minimum size.",
            Cat::Duplicate => "Files with identical content. Keep at least one copy of each group.",
            Cat::TempCache => "Temp folder items and app/browser caches. Apps recreate these as needed.",
            Cat::OldDownload => "Installers, disk images and archives sitting in Downloads for a while.",
            Cat::DevArtifact => {
                "node_modules, Rust target, Python venv/__pycache__, .NET bin/obj and similar in projects \
                 untouched for a while. They can be rebuilt."
            }
            Cat::LogDump => "Crash dumps and old, large log files.",
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub large_mb: u64,
    pub old_days: u64,
    pub old_min_mb: u64,
    pub find_dupes: bool,
    pub dup_min_mb: u64,
    pub download_days: u64,
    pub dev_days: u64,
    pub temp_days: u64,
    pub log_days: u64,
    /// Also offer large/old/duplicate files inside AppData (app settings and data).
    pub include_app_data: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            large_mb: 500,
            old_days: 365,
            old_min_mb: 50,
            find_dupes: true,
            dup_min_mb: 1,
            download_days: 90,
            dev_days: 30,
            temp_days: 2,
            log_days: 30,
            include_app_data: false,
        }
    }
}

// Where a node sits. "Inherited" bits pass from a folder to everything below it.
mod ctx {
    pub const PROTECTED: u16 = 1 << 0; // inherited: system areas, never offered
    pub const APPDATA: u16 = 1 << 1; // inherited
    pub const DOWNLOADS: u16 = 1 << 2; // inherited
    pub const DOT: u16 = 1 << 3; // inherited: below a folder whose name starts with '.'
    pub const COVERED: u16 = 1 << 4; // inherited: below a folder that is itself offered (or a dev artifact)
    pub const INHERITED: u16 = PROTECTED | APPDATA | DOWNLOADS | DOT | COVERED;

    pub const DRIVE_ROOT: u16 = 1 << 8;
    pub const USERS_DIR: u16 = 1 << 9; // C:\Users
    pub const PROFILE: u16 = 1 << 10; // C:\Users\name
    pub const APPDATA_DIR: u16 = 1 << 11; // ...\AppData
    pub const LOCAL_DIR: u16 = 1 << 12; // ...\AppData\Local
    pub const TEMP_DIR: u16 = 1 << 13; // ...\AppData\Local\Temp
}

// Marks on a folder from the files directly inside it.
mod mark {
    pub const CACHEDIR_TAG: u8 = 1; // Cargo target dirs and other caches
    pub const PYVENV: u8 = 2;
    pub const DOTNET_PROJECT: u8 = 4;
}

pub struct Context {
    /// Total size of a folder's contents (or a file's own size).
    pub total: Vec<u64>,
    /// Newest modification time inside a folder (or a file's own time).
    pub newest: Vec<i64>,
    /// Ctx bits that apply to this node's children (inherited bits + this folder's own role).
    child_ctx: Vec<u16>,
    marks: Vec<u8>,
}

impl Context {
    pub fn compute(store: &Store) -> Context {
        let n = store.len();
        let nodes = &store.nodes;
        let mut total: Vec<u64> = nodes.iter().map(|x| x.size).collect();
        let mut newest: Vec<i64> = nodes.iter().map(|x| x.mtime).collect();
        let mut marks = vec![0u8; n];
        for i in (0..n).rev() {
            let p = nodes[i].parent;
            if p == NO_PARENT {
                continue;
            }
            let p = p as usize;
            total[p] += total[i];
            newest[p] = newest[p].max(newest[i]);
            if !nodes[i].is_dir() {
                let name = store.name(i as u32);
                if name == "CACHEDIR.TAG" {
                    marks[p] |= mark::CACHEDIR_TAG;
                } else if name == "pyvenv.cfg" {
                    marks[p] |= mark::PYVENV;
                } else if has_ext(name, &["csproj", "vbproj", "fsproj"]) {
                    marks[p] |= mark::DOTNET_PROJECT;
                }
            }
        }
        let mut child_ctx = vec![0u16; n];
        for i in 0..n {
            let node = nodes[i];
            if !node.is_dir() {
                continue;
            }
            child_ctx[i] = if node.parent == NO_PARENT {
                root_ctx(store.name(i as u32))
            } else {
                let parent_ctx = child_ctx[node.parent as usize];
                let lower = store.name(i as u32).to_lowercase();
                let mut c = folder_ctx(parent_ctx, &lower, node.flags);
                if is_covering_folder(parent_ctx, &lower, marks[i], marks[node.parent as usize]) {
                    c |= ctx::COVERED;
                }
                c
            };
        }
        Context {
            total,
            newest,
            child_ctx,
            marks,
        }
    }

    /// The context a node lives in, i.e. its parent's child context.
    fn ctx_of(&self, store: &Store, i: usize) -> u16 {
        match store.nodes[i].parent {
            NO_PARENT => 0,
            p => self.child_ctx[p as usize],
        }
    }
}

/// Context for a scan root. For a folder scan (not a whole drive), replay its
/// path components so that e.g. scanning `C:\Users\me\AppData` still knows it is AppData.
fn root_ctx(root: &str) -> u16 {
    let parts: Vec<String> = root
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    let mut c = ctx::DRIVE_ROOT;
    let start = if parts.first().is_some_and(|p| p.ends_with(':')) {
        1
    } else {
        0
    };
    for p in &parts[start..] {
        c = folder_ctx(c, p, 0);
    }
    c
}

/// Context passed to the children of folder `lower` (lowercase name) that sits in `parent`.
fn folder_ctx(parent: u16, lower: &str, flags: u16) -> u16 {
    let mut c = parent & ctx::INHERITED;
    if parent & ctx::DRIVE_ROOT != 0 {
        if is_protected_top_level(lower) || flags & flag::SYSTEM != 0 {
            c |= ctx::PROTECTED;
        }
        // "/home" plays the part of "Users" when testing on Linux.
        if lower == "users" || (cfg!(unix) && lower == "home") {
            c |= ctx::USERS_DIR;
        }
    }
    if flags & flag::SYSTEM != 0 {
        c |= ctx::PROTECTED;
    }
    if parent & ctx::USERS_DIR != 0 {
        if matches!(lower, "default" | "default user" | "all users") {
            c |= ctx::PROTECTED;
        } else {
            c |= ctx::PROFILE;
        }
    }
    if parent & ctx::PROFILE != 0 && lower == "downloads" {
        c |= ctx::DOWNLOADS;
    }
    if lower == "appdata" {
        c |= ctx::APPDATA | ctx::APPDATA_DIR;
    }
    if parent & ctx::APPDATA_DIR != 0 && lower == "local" {
        c |= ctx::LOCAL_DIR;
    }
    if parent & ctx::LOCAL_DIR != 0 && lower == "temp" {
        c |= ctx::TEMP_DIR;
    }
    if lower.starts_with('.') {
        c |= ctx::DOT;
    }
    c
}

fn is_protected_top_level(lower: &str) -> bool {
    matches!(
        lower,
        "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "$recycle.bin"
            | "system volume information"
            | "recovery"
            | "boot"
            | "efi"
            | "$winreagent"
            | "$windows.~bt"
            | "$windows.~ws"
            | "$sysreset"
            | "$getcurrent"
            | "config.msi"
            | "msocache"
            | "windows.old"
            | "onedrivetemp"
    ) || (cfg!(unix)
        && matches!(
            lower,
            "usr" | "bin" | "sbin" | "lib" | "lib64" | "etc" | "var" | "boot" | "opt" | "snap"
        ))
}

const CACHE_DIR_NAMES: &[&str] = &[
    "cache",
    "cache2",
    "code cache",
    "gpucache",
    "dawncache",
    "dawngraphitecache",
    "dawnwebgpucache",
    "graphitedawncache",
    "grshadercache",
    "shadercache",
    "cachestorage",
    "inetcache",
    "d3dscache",
    "dxcache",
    "glcache",
];

/// Which kind of offered folder this is, if any (ignoring age and size).
fn folder_kind(parent_ctx: u16, lower: &str, own_marks: u8, parent_marks: u8) -> Option<Cat> {
    if parent_ctx & (ctx::PROTECTED | ctx::COVERED) != 0 {
        return None;
    }
    if parent_ctx & ctx::TEMP_DIR != 0 {
        return Some(Cat::TempCache);
    }
    if parent_ctx & ctx::APPDATA != 0 {
        if CACHE_DIR_NAMES.contains(&lower) {
            return Some(Cat::TempCache);
        }
        if parent_ctx & ctx::LOCAL_DIR != 0 && lower == "crashdumps" {
            return Some(Cat::LogDump);
        }
        return None;
    }
    if parent_ctx & ctx::DOT != 0 {
        return None; // tool folders like .vscode\extensions need their node_modules
    }
    let dev = match lower {
        "node_modules" | "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".tox" | ".next"
        | ".nuxt" | ".parcel-cache" | ".turbo" | ".svelte-kit" => true,
        "target" => own_marks & mark::CACHEDIR_TAG != 0,
        ".venv" | "venv" | "env" => own_marks & mark::PYVENV != 0,
        "bin" | "obj" => parent_marks & mark::DOTNET_PROJECT != 0,
        _ => false,
    };
    dev.then_some(Cat::DevArtifact)
}

/// Folders whose insides are never listed one by one (the folder itself may be offered).
fn is_covering_folder(parent_ctx: u16, lower: &str, own_marks: u8, parent_marks: u8) -> bool {
    folder_kind(parent_ctx, lower, own_marks, parent_marks).is_some()
}

fn has_ext(name: &str, exts: &[&str]) -> bool {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => exts.iter().any(|e| ext.eq_ignore_ascii_case(e)),
        _ => false,
    }
}

const DOWNLOAD_EXTS: &[&str] = &[
    "exe",
    "msi",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "iso",
    "img",
    "zip",
    "7z",
    "rar",
    "cab",
    "dmg",
];
const DUMP_EXTS: &[&str] = &["dmp", "mdmp", "hdmp"];
const LOG_EXTS: &[&str] = &["log", "etl"];

pub struct Candidate {
    pub node: u32,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub cats: u16,
    /// Duplicate group id (0 = none).
    pub dup_group: u32,
    pub path: String,
    /// Byte index where the file name starts in `path`.
    pub name_at: usize,
    pub checked: bool,
}

impl Candidate {
    pub fn name(&self) -> &str {
        &self.path[self.name_at..]
    }
    pub fn folder(&self) -> &str {
        &self.path[..self.name_at]
    }
    pub fn has(&self, c: Cat) -> bool {
        self.cats & c.bit() != 0
    }
}

pub const MB: u64 = 1 << 20;
const DAY: i64 = 86_400;

/// Whether a file may be offered as large/old/duplicate. Shared with the duplicate finder.
fn plain_file_ok(store: &Store, cx: &Context, s: &Settings, i: usize) -> bool {
    let n = store.nodes[i];
    let c = cx.ctx_of(store, i);
    !n.is_dir()
        && n.flags & (flag::SYSTEM | flag::REPARSE | flag::CLOUD | flag::HARDLINK) == 0
        && c & (ctx::PROTECTED | ctx::COVERED) == 0
        && (s.include_app_data || c & ctx::APPDATA == 0)
}

/// Files the duplicate finder should look at.
pub fn dup_eligible(store: &Store, cx: &Context, s: &Settings) -> Vec<u32> {
    let min = s.dup_min_mb.max(1) * MB;
    (0..store.len())
        .filter(|&i| store.nodes[i].size >= min && plain_file_ok(store, cx, s, i))
        .map(|i| i as u32)
        .collect()
}

pub fn classify(store: &Store, cx: &Context, s: &Settings, dups: &HashMap<u32, u32>, now: i64) -> Vec<Candidate> {
    let mut out: Vec<(u32, u16, u32)> = Vec::new();
    let older = |t: i64, days: u64| t < now - days as i64 * DAY;
    for i in 0..store.len() {
        let n = store.nodes[i];
        if n.parent == NO_PARENT || n.flags & (flag::SYSTEM | flag::REPARSE | flag::CLOUD) != 0 {
            continue;
        }
        let c = cx.ctx_of(store, i);
        if c & (ctx::PROTECTED | ctx::COVERED) != 0 {
            continue;
        }
        let mut cats = 0u16;
        if n.is_dir() {
            let lower = store.name(i as u32).to_lowercase();
            let parent_marks = cx.marks[n.parent as usize];
            match folder_kind(c, &lower, cx.marks[i], parent_marks) {
                Some(Cat::TempCache) => {
                    let age = if c & ctx::TEMP_DIR != 0 { s.temp_days } else { 0 };
                    if older(cx.newest[i], age) && cx.total[i] >= MB {
                        cats |= Cat::TempCache.bit();
                    }
                }
                Some(Cat::DevArtifact) => {
                    if older(cx.newest[i], s.dev_days) && cx.total[i] >= MB {
                        cats |= Cat::DevArtifact.bit();
                    }
                }
                Some(k) if cx.total[i] > 0 => cats |= k.bit(),
                _ => {}
            }
        } else {
            let name = store.name(i as u32);
            if c & ctx::TEMP_DIR != 0 && older(n.mtime, s.temp_days) && n.size > 0 {
                cats |= Cat::TempCache.bit();
            }
            if has_ext(name, DUMP_EXTS) && n.size > 0 {
                cats |= Cat::LogDump.bit();
            }
            if has_ext(name, LOG_EXTS) && n.size >= MB && older(n.mtime, s.log_days) {
                cats |= Cat::LogDump.bit();
            }
            if c & ctx::DOWNLOADS != 0 && has_ext(name, DOWNLOAD_EXTS) && older(n.mtime, s.download_days) {
                cats |= Cat::OldDownload.bit();
            }
            if plain_file_ok(store, cx, s, i) {
                if n.size >= s.large_mb * MB {
                    cats |= Cat::Large.bit();
                }
                if n.size >= s.old_min_mb * MB && older(n.mtime, s.old_days) {
                    cats |= Cat::Old.bit();
                }
            }
            if dups.contains_key(&(i as u32)) {
                cats |= Cat::Duplicate.bit();
            }
        }
        if cats != 0 {
            out.push((i as u32, cats, dups.get(&(i as u32)).copied().unwrap_or(0)));
        }
    }

    use rayon::prelude::*;
    out.into_par_iter()
        .map(|(i, cats, dup_group)| {
            let path = store.path(i);
            let name_at = path.len() - store.name(i).len();
            let n = store.nodes[i as usize];
            Candidate {
                node: i,
                is_dir: n.is_dir(),
                size: cx.total[i as usize],
                mtime: if n.is_dir() { cx.newest[i as usize] } else { n.mtime },
                cats,
                dup_group,
                path,
                name_at,
                checked: false,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::flag;

    const NOW: i64 = 1_800_000_000;
    const D: i64 = 86_400;

    /// Builds a store from (path, size, age in days, flags); folders are created as needed.
    fn build(files: &[(&str, u64, i64, u16)]) -> Store {
        let mut st = Store::default();
        st.push(NO_PARENT, "C:\\", 0, NOW, flag::DIR);
        let mut dirs: HashMap<String, u32> = HashMap::new();
        for &(path, size, age, flags) in files {
            let parts: Vec<&str> = path.split('\\').collect();
            let mut parent = 0u32;
            let mut key = String::new();
            for (k, part) in parts.iter().enumerate() {
                key.push('\\');
                key.push_str(part);
                let last = k == parts.len() - 1;
                if last && !path.ends_with('\\') {
                    st.push(parent, part, size, NOW - age * D, flags);
                } else if !part.is_empty() {
                    parent = *dirs
                        .entry(key.clone())
                        .or_insert_with(|| st.push(parent, part, 0, NOW - age * D, flag::DIR | flags));
                }
            }
        }
        st
    }

    fn found(st: &Store, s: &Settings, dups: &HashMap<u32, u32>) -> HashMap<String, u16> {
        let cx = Context::compute(st);
        classify(st, &cx, s, dups, NOW)
            .into_iter()
            .map(|c| (c.path.replace('/', "\\"), c.cats))
            .collect()
    }

    #[test]
    fn rules() {
        let st = build(&[
            ("Windows\\System32\\huge.dll", 900 * MB, 900, 0),
            ("Program Files\\Game\\data.pak", 4000 * MB, 900, 0),
            ("pagefile.sys", 8000 * MB, 1, flag::SYSTEM | flag::HIDDEN),
            ("Users\\bob\\Videos\\movie.mkv", 2000 * MB, 10, 0),
            ("Users\\bob\\Documents\\old.zip", 60 * MB, 800, 0),
            ("Users\\bob\\Documents\\small_old.txt", 1000, 800, 0),
            ("Users\\bob\\Documents\\cloud.pptx", 900 * MB, 800, flag::CLOUD),
            ("Users\\bob\\Downloads\\setup.exe", 5 * MB, 200, 0),
            ("Users\\bob\\Downloads\\new_setup.exe", 5 * MB, 5, 0),
            ("Users\\bob\\Downloads\\photo.jpg", 5 * MB, 400, 0),
            ("Users\\bob\\AppData\\Local\\Temp\\old.tmp", 2 * MB, 10, 0),
            ("Users\\bob\\AppData\\Local\\Temp\\fresh.tmp", 2 * MB, 0, 0),
            ("Users\\bob\\AppData\\Local\\Temp\\olddir\\a.bin", 3 * MB, 10, 0),
            (
                "Users\\bob\\AppData\\Local\\Google\\Chrome\\User Data\\Default\\Cache\\Cache_Data\\f_1",
                50 * MB,
                1,
                0,
            ),
            ("Users\\bob\\AppData\\Local\\Docker\\wsl\\ext4.vhdx", 30000 * MB, 900, 0),
            ("Users\\bob\\AppData\\Local\\CrashDumps\\app.dmp", 300 * MB, 3, 0),
            ("Users\\bob\\proj\\web\\node_modules\\react\\index.js", 20 * MB, 100, 0),
            ("Users\\bob\\proj\\web\\node_modules\\big\\blob.bin", 900 * MB, 100, 0),
            ("Users\\bob\\proj\\web\\src\\app.js", 1000, 100, 0),
            ("Users\\bob\\proj\\active\\node_modules\\x.js", 20 * MB, 1, 0),
            ("Users\\bob\\proj\\rs\\target\\CACHEDIR.TAG", 100, 100, 0),
            ("Users\\bob\\proj\\rs\\target\\debug\\app.exe", 50 * MB, 100, 0),
            ("Users\\bob\\proj\\other\\target\\keep.bin", 50 * MB, 100, 0),
            (
                "Users\\bob\\.vscode\\extensions\\ext\\node_modules\\a.js",
                50 * MB,
                100,
                0,
            ),
            ("Users\\bob\\logs\\server.log", 5 * MB, 100, 0),
            ("Users\\bob\\hard.bin", 900 * MB, 900, flag::HARDLINK),
        ]);
        let f = found(&st, &Settings::default(), &HashMap::new());
        let has = |p: &str, c: Cat| f.get(&format!("C:\\{p}")).is_some_and(|b| b & c.bit() != 0);
        let absent = |p: &str| !f.contains_key(&format!("C:\\{p}"));
        for (k, v) in &f {
            println!("{k}: {v:#b}");
        }

        assert!(absent("Windows\\System32\\huge.dll"));
        assert!(absent("Program Files\\Game\\data.pak"));
        assert!(absent("pagefile.sys"));
        assert!(has("Users\\bob\\Videos\\movie.mkv", Cat::Large));
        assert!(!has("Users\\bob\\Videos\\movie.mkv", Cat::Old));
        assert!(has("Users\\bob\\Documents\\old.zip", Cat::Old));
        assert!(absent("Users\\bob\\Documents\\small_old.txt"));
        assert!(absent("Users\\bob\\Documents\\cloud.pptx"));
        assert!(has("Users\\bob\\Downloads\\setup.exe", Cat::OldDownload));
        assert!(absent("Users\\bob\\Downloads\\new_setup.exe"));
        assert!(absent("Users\\bob\\Downloads\\photo.jpg"));
        assert!(has("Users\\bob\\AppData\\Local\\Temp\\old.tmp", Cat::TempCache));
        assert!(absent("Users\\bob\\AppData\\Local\\Temp\\fresh.tmp"));
        assert!(has("Users\\bob\\AppData\\Local\\Temp\\olddir", Cat::TempCache));
        assert!(absent("Users\\bob\\AppData\\Local\\Temp\\olddir\\a.bin"));
        assert!(has(
            "Users\\bob\\AppData\\Local\\Google\\Chrome\\User Data\\Default\\Cache",
            Cat::TempCache
        ));
        assert!(absent(
            "Users\\bob\\AppData\\Local\\Google\\Chrome\\User Data\\Default\\Cache\\Cache_Data"
        ));
        assert!(absent("Users\\bob\\AppData\\Local\\Docker\\wsl\\ext4.vhdx"));
        assert!(has("Users\\bob\\AppData\\Local\\CrashDumps", Cat::LogDump));
        assert!(has("Users\\bob\\proj\\web\\node_modules", Cat::DevArtifact));
        assert!(absent("Users\\bob\\proj\\web\\node_modules\\big\\blob.bin"));
        assert!(absent("Users\\bob\\proj\\active\\node_modules"));
        assert!(has("Users\\bob\\proj\\rs\\target", Cat::DevArtifact));
        assert!(absent("Users\\bob\\proj\\other\\target"));
        assert!(absent("Users\\bob\\.vscode\\extensions\\ext\\node_modules"));
        assert!(has("Users\\bob\\logs\\server.log", Cat::LogDump));
        assert!(absent("Users\\bob\\hard.bin"));

        // With app data included, the big Docker disk shows up as large and old.
        let s = Settings {
            include_app_data: true,
            ..Settings::default()
        };
        let f2 = found(&st, &s, &HashMap::new());
        assert!(
            f2.get("C:\\Users\\bob\\AppData\\Local\\Docker\\wsl\\ext4.vhdx")
                .is_some_and(|b| b & Cat::Large.bit() != 0)
        );

        // Folder sizes add up.
        let cx = Context::compute(&st);
        let nm = (0..st.len() as u32)
            .find(|&i| st.path(i).replace('/', "\\") == "C:\\Users\\bob\\proj\\web\\node_modules")
            .unwrap();
        assert_eq!(cx.total[nm as usize], 920 * MB);
    }
}
