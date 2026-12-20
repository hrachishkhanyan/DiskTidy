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
    Environment,
    /// Model downloads and package/tool caches, offered as whole folders.
    Redownload,
    /// Large folders that no other rule explains. Shown for review, never ticked in bulk.
    BigFolder,
    /// Duplicate copies that belong to an environment, package folder or app. Shown, never tickable.
    InUseDuplicate,
}

impl Cat {
    pub const ALL: [Cat; 11] = [
        Cat::Large,
        Cat::Old,
        Cat::Duplicate,
        Cat::TempCache,
        Cat::OldDownload,
        Cat::DevArtifact,
        Cat::Environment,
        Cat::Redownload,
        Cat::LogDump,
        Cat::BigFolder,
        Cat::InUseDuplicate,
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
            Cat::Environment => "Environments",
            Cat::Redownload => "Re-downloadable caches",
            Cat::InUseDuplicate => "Duplicates in use",
            Cat::BigFolder => "Unexplained big folders",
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
            Cat::Environment => {
                "Conda environments and Python virtual environments, as whole folders. If you no longer use one, \
                 removing the whole folder frees its space safely (for conda, `conda env remove -n NAME` does the same)."
            }
            Cat::Redownload => {
                "Downloaded models (Hugging Face, PyTorch, LM Studio) and package or tool caches (~\\.cache, pip, uv, Poetry, npm, Yarn, \
                 rattler, Gradle, Maven, NuGet, Cargo, Expo), each as a whole folder. Programs download what they need again, \
                 which costs time and bandwidth."
            }
            Cat::BigFolder => {
                "Folders holding a lot of space that no other rule explains. Each byte is counted once, in the \
                 deepest folder that holds most of it. Check what a folder is before removing it: the AI advisor \
                 can help. Not part of Everything."
            }
            Cat::InUseDuplicate => {
                "Identical copies that belong to a conda env, venv, package folder or installed app. Each owner needs \
                 its own copy, so these cannot be ticked. Shown for information only."
            }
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
    /// Report folders holding at least this much unexplained space.
    pub big_folder_gb: u64,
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
            big_folder_gb: 1,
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
    pub const CACHEDIR_TAG: u16 = 1; // Cargo target dirs and other caches
    pub const PYVENV: u16 = 2;
    pub const DOTNET_PROJECT: u16 = 4;
    pub const CONDA_META: u16 = 8; // has a conda-meta subfolder: a conda environment
    pub const CONDA_BASE: u16 = 16; // has a condabin subfolder: the conda installation itself
    pub const HAS_EXE: u16 = 32;
    pub const HAS_DLL: u16 = 64;
    pub const UPROJECT: u16 = 128; // has a .uproject file: an Unreal Engine project
    pub const UNITY_ASSETS: u16 = 256; // has an Assets subfolder
    pub const UNITY_SETTINGS: u16 = 512; // has a ProjectSettings subfolder
    pub const UNITY: u16 = UNITY_ASSETS | UNITY_SETTINGS;
    pub const REDOWNLOAD: u16 = 1024; // the folder itself is a re-downloadable cache (set from its path)
}

/// A folder that owns the files below it: removing any single file breaks the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerKind {
    None,
    CondaBase,
    CondaEnv,
    Venv,
    SitePackages,
    NodeModules,
    Git,
    Steam,
    PackageCache,
    App,
    /// A tool's own folder in the user profile, such as .lmstudio or .vscode.
    Tool,
    UnrealProject,
    UnityProject,
}

impl OwnerKind {
    pub fn label(self) -> &'static str {
        match self {
            OwnerKind::None => "",
            OwnerKind::CondaBase => "conda installation",
            OwnerKind::CondaEnv => "conda env",
            OwnerKind::Venv => "Python venv",
            OwnerKind::SitePackages => "Python packages",
            OwnerKind::NodeModules => "node_modules",
            OwnerKind::Git => "Git repository",
            OwnerKind::Steam => "Steam library",
            OwnerKind::PackageCache => "package cache",
            OwnerKind::App => "app",
            OwnerKind::Tool => "tool",
            OwnerKind::UnrealProject => "Unreal project",
            OwnerKind::UnityProject => "Unity project",
        }
    }

    /// Owners that name what a user would recognize (an env or an app rather than "site-packages").
    fn is_top_level(self) -> bool {
        !matches!(self, OwnerKind::None | OwnerKind::SitePackages | OwnerKind::NodeModules)
    }
}

const NO_OWNER: u32 = u32::MAX;

fn owner_kind(lower: &str, marks: u16, parent_ctx: u16) -> OwnerKind {
    if marks & mark::CONDA_META != 0 {
        return if marks & mark::CONDA_BASE != 0 {
            OwnerKind::CondaBase
        } else {
            OwnerKind::CondaEnv
        };
    }
    if marks & mark::PYVENV != 0 {
        return OwnerKind::Venv;
    }
    if marks & mark::UPROJECT != 0 {
        return OwnerKind::UnrealProject;
    }
    if marks & mark::UNITY == mark::UNITY {
        return OwnerKind::UnityProject;
    }
    match lower {
        "site-packages" | "dist-packages" => return OwnerKind::SitePackages,
        "node_modules" => return OwnerKind::NodeModules,
        ".git" => return OwnerKind::Git,
        "steamapps" => return OwnerKind::Steam,
        ".nuget" | ".m2" | ".gradle" | ".cargo" | ".rustup" | ".conda" | "pkgs" => return OwnerKind::PackageCache,
        _ => {}
    }
    // Tools keep their runtime, extensions and data in a dot folder in the profile
    // (.lmstudio, .vscode, .docker, ...). ~\.cache is a cache, not a tool.
    if parent_ctx & ctx::PROFILE != 0 && lower.starts_with('.') && lower != ".cache" {
        return OwnerKind::Tool;
    }
    // A folder holding both programs and their libraries is an installed (or portable) app,
    // unless it is one of the user's own top-level folders such as Downloads or Desktop.
    let top = ctx::DRIVE_ROOT | ctx::USERS_DIR | ctx::PROFILE;
    if marks & mark::HAS_EXE != 0 && marks & mark::HAS_DLL != 0 && parent_ctx & top == 0 {
        return OwnerKind::App;
    }
    OwnerKind::None
}

pub struct Context {
    /// Total size of a folder's contents (or a file's own size).
    pub total: Vec<u64>,
    /// Newest modification time inside a folder (or a file's own time).
    pub newest: Vec<i64>,
    /// Ctx bits that apply to this node's children (inherited bits + this folder's own role).
    child_ctx: Vec<u16>,
    marks: Vec<u16>,
    /// For folders: what kind of owner the folder itself is.
    pub owner_kind: Vec<OwnerKind>,
    /// For folders: the nearest owner folder at or above it (what owns its children).
    child_owner: Vec<u32>,
}

impl Context {
    pub fn compute(store: &Store) -> Context {
        let n = store.len();
        let nodes = &store.nodes;
        // Hard-linked files share their data with another name, so removing them frees nothing.
        let mut total: Vec<u64> = nodes
            .iter()
            .map(|x| if x.flags & flag::HARDLINK != 0 { 0 } else { x.size })
            .collect();
        let mut newest: Vec<i64> = nodes.iter().map(|x| x.mtime).collect();
        let mut marks = vec![0u16; n];
        for i in (0..n).rev() {
            let p = nodes[i].parent;
            if p == NO_PARENT {
                continue;
            }
            let p = p as usize;
            total[p] += total[i];
            newest[p] = newest[p].max(newest[i]);
            let name = store.name(i as u32);
            if nodes[i].is_dir() {
                if name.eq_ignore_ascii_case("conda-meta") {
                    marks[p] |= mark::CONDA_META;
                } else if name.eq_ignore_ascii_case("condabin") {
                    marks[p] |= mark::CONDA_BASE;
                } else if name == "Assets" {
                    marks[p] |= mark::UNITY_ASSETS;
                } else if name == "ProjectSettings" {
                    marks[p] |= mark::UNITY_SETTINGS;
                }
            } else if name == "CACHEDIR.TAG" {
                marks[p] |= mark::CACHEDIR_TAG;
            } else if name == "pyvenv.cfg" {
                marks[p] |= mark::PYVENV;
            } else if has_ext(name, &["csproj", "vbproj", "fsproj"]) {
                marks[p] |= mark::DOTNET_PROJECT;
            } else if has_ext(name, &["exe"]) {
                marks[p] |= mark::HAS_EXE;
            } else if has_ext(name, &["dll"]) {
                marks[p] |= mark::HAS_DLL;
            } else if has_ext(name, &["uproject"]) {
                marks[p] |= mark::UPROJECT;
            }
        }
        let mut child_ctx = vec![0u16; n];
        let mut owner_kind_v = vec![OwnerKind::None; n];
        let mut child_owner = vec![NO_OWNER; n];
        // Paths relative to a user profile, kept only for the first few levels (e.g. ".cache\\pip").
        let mut profile_rel: HashMap<u32, String> = HashMap::new();
        for i in 0..n {
            let node = nodes[i];
            if !node.is_dir() {
                continue;
            }
            let lower = store.name(i as u32).to_lowercase();
            let (parent_ctx, parent_owner) = match node.parent {
                NO_PARENT => (0, NO_OWNER),
                p => (child_ctx[p as usize], child_owner[p as usize]),
            };
            if node.parent != NO_PARENT {
                let rel = if parent_ctx & ctx::PROFILE != 0 {
                    Some(lower.clone())
                } else {
                    profile_rel
                        .get(&node.parent)
                        .filter(|r| r.matches('\\').count() < 3)
                        .map(|r| format!("{r}\\{lower}"))
                };
                if let Some(rel) = rel {
                    if is_redownload_cache(&rel) {
                        marks[i] |= mark::REDOWNLOAD;
                    }
                    profile_rel.insert(i as u32, rel);
                }
            }
            child_ctx[i] = if node.parent == NO_PARENT {
                root_ctx(store.name(i as u32))
            } else {
                let mut c = folder_ctx(parent_ctx, &lower, node.flags);
                if is_covering_folder(parent_ctx, &lower, marks[i], marks[node.parent as usize]) {
                    c |= ctx::COVERED;
                }
                c
            };
            owner_kind_v[i] = owner_kind(&lower, marks[i], parent_ctx);
            child_owner[i] = if owner_kind_v[i] != OwnerKind::None {
                i as u32
            } else {
                parent_owner
            };
        }
        Context {
            total,
            newest,
            child_ctx,
            marks,
            owner_kind: owner_kind_v,
            child_owner,
        }
    }

    /// The nearest owner folder above node `i`, if any.
    pub fn owner_of(&self, store: &Store, i: usize) -> Option<u32> {
        match store.nodes[i].parent {
            NO_PARENT => None,
            p => Some(self.child_owner[p as usize]).filter(|&o| o != NO_OWNER),
        }
    }

    /// "conda env 'stable_dif'": names the most recognizable owner of node `i`.
    pub fn owner_label(&self, store: &Store, i: usize) -> Option<String> {
        let nearest = self.owner_of(store, i)?;
        let mut o = Some(nearest);
        let mut chosen = nearest;
        while let Some(cur) = o {
            if self.owner_kind[cur as usize].is_top_level() {
                chosen = cur;
                break;
            }
            o = self.owner_of(store, cur as usize);
        }
        let kind = self.owner_kind[chosen as usize];
        let name_node = match (kind, store.nodes[chosen as usize].parent) {
            (OwnerKind::Git, p) if p != NO_PARENT => p,
            _ => chosen,
        };
        Some(format!("{} '{}'", kind.label(), store.name(name_node)))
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

/// Profile-relative folders (lowercase, `\\`-separated) that are caches of things a program
/// downloads again when needed: models, packages, app bundles.
fn is_redownload_cache(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('\\').collect();
    match parts.as_slice() {
        // ~\.cache follows the XDG cache convention: everything in it may be deleted.
        [".cache", x] => !matches!(*x, "huggingface" | "torch"),
        [".cache", "huggingface", "hub", x] => {
            x.starts_with("models--") || x.starts_with("datasets--") || x.starts_with("spaces--")
        }
        [".cache", "huggingface", x] => *x != "hub",
        [".cache", "torch", "hub", _] => true,
        [".cache", "torch", x] => *x != "hub",
        [".expo", x] => matches!(*x, "expo-go" | "android-apk-cache" | "ios-simulator-app-cache"),
        [".lmstudio", "models", _, _] => true,
        [".gradle", "caches"] | [".m2", "repository"] | [".nuget", "packages"] | [".cargo", "registry"] => true,
        [".npm", "_cacache"] | ["appdata", "local", "npm-cache"] => true,
        // Package managers that keep their download cache in a folder named "cache" in AppData\Local.
        [
            "appdata",
            "local",
            "pip" | "uv" | "yarn" | "rattler" | "pypoetry",
            "cache",
        ] => true,
        _ => false,
    }
}

/// Which kind of offered folder this is, if any (ignoring age and size).
fn folder_kind(parent_ctx: u16, lower: &str, own_marks: u16, parent_marks: u16) -> Option<Cat> {
    if parent_ctx & (ctx::PROTECTED | ctx::COVERED) != 0 {
        return None;
    }
    if own_marks & mark::REDOWNLOAD != 0 {
        return Some(Cat::Redownload);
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
        "bin" => parent_marks & mark::DOTNET_PROJECT != 0,
        "obj" => parent_marks & mark::DOTNET_PROJECT != 0 || parent_marks & mark::UNITY == mark::UNITY,
        // Unreal Engine rebuilds these; Saved (settings, autosaves) and Binaries are left alone.
        "intermediate" | "deriveddatacache" => parent_marks & mark::UPROJECT != 0,
        // Unity regenerates these from Assets.
        "library" | "temp" | "logs" => parent_marks & mark::UNITY == mark::UNITY,
        _ => false,
    };
    dev.then_some(Cat::DevArtifact)
}

/// Folders whose insides are never listed one by one (the folder itself may be offered).
fn is_covering_folder(parent_ctx: u16, lower: &str, own_marks: u16, parent_marks: u16) -> bool {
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
    /// Only shown for information (e.g. a duplicate an environment needs): cannot be ticked.
    pub locked: bool,
    /// Included in "Everything" and in "Tick all shown".
    pub bulk: bool,
    /// Who owns it (in-use duplicates) or what it is (environments).
    pub note: Option<String>,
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
                    // Not inside an app or environment, which may need its node_modules etc.
                    let owner_ok = match cx.owner_of(store, i) {
                        None => true,
                        // Build output directly inside a game project is the project's to rebuild.
                        Some(o) => {
                            o == n.parent
                                && matches!(
                                    cx.owner_kind[o as usize],
                                    OwnerKind::UnrealProject | OwnerKind::UnityProject
                                )
                        }
                    };
                    if older(cx.newest[i], s.dev_days) && cx.total[i] >= MB && owner_ok {
                        cats |= Cat::DevArtifact.bit();
                    }
                }
                Some(Cat::Redownload) if cx.total[i] >= MB => cats |= Cat::Redownload.bit(),
                Some(Cat::Redownload) => {}
                Some(k) if cx.total[i] > 0 => cats |= k.bit(),
                _ => {}
            }
            if matches!(cx.owner_kind[i], OwnerKind::CondaEnv | OwnerKind::Venv) && cx.total[i] >= MB {
                cats |= Cat::Environment.bit();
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
            let owned = cx.owner_of(store, i).is_some();
            if !owned && plain_file_ok(store, cx, s, i) {
                if n.size >= s.large_mb * MB {
                    cats |= Cat::Large.bit();
                }
                if n.size >= s.old_min_mb * MB && older(n.mtime, s.old_days) {
                    cats |= Cat::Old.bit();
                }
            }
            if dups.contains_key(&(i as u32)) {
                cats |= if owned {
                    Cat::InUseDuplicate.bit()
                } else {
                    Cat::Duplicate.bit()
                };
            }
        }
        if cats != 0 {
            out.push((i as u32, cats, dups.get(&(i as u32)).copied().unwrap_or(0)));
        }
    }

    let big = big_folders(store, cx, &out, s.big_folder_gb * 1024 * MB);

    use rayon::prelude::*;
    let mut cands: Vec<Candidate> = out
        .into_par_iter()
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
                locked: cats & !Cat::InUseDuplicate.bit() == 0,
                bulk: cats & !Cat::InUseDuplicate.bit() != 0,
                note: if cats & Cat::InUseDuplicate.bit() != 0 {
                    cx.owner_label(store, i as usize)
                } else if cats & Cat::Environment.bit() != 0 {
                    Some(cx.owner_kind[i as usize].label().to_string())
                } else {
                    None
                },
            }
        })
        .collect();
    cands.extend(big.into_iter().map(|(i, unexplained)| {
        let path = store.path(i);
        let name_at = path.len() - store.name(i).len();
        let owned = cx.owner_of(store, i as usize).is_some();
        Candidate {
            node: i,
            is_dir: true,
            size: unexplained,
            mtime: cx.newest[i as usize],
            cats: Cat::BigFolder.bit(),
            dup_group: 0,
            path,
            name_at,
            checked: false,
            locked: owned,
            bulk: false,
            note: cx.owner_label(store, i as usize).filter(|_| owned),
        }
    }));
    cands
}

/// Folders holding at least `min` bytes that no candidate accounts for. Works bottom-up and
/// hands every unexplained byte to at most one folder: the deepest one where it adds up to `min`.
fn big_folders(store: &Store, cx: &Context, cands: &[(u32, u16, u32)], min: u64) -> Vec<(u32, u64)> {
    let n = store.len();
    let mut explained = vec![0u64; n];
    let mut is_cand = vec![false; n];
    for &(i, _, _) in cands {
        explained[i as usize] += cx.total[i as usize];
        is_cand[i as usize] = true;
    }
    let mut claimed = vec![0u64; n];
    let mut out = Vec::new();
    for i in (0..n).rev() {
        let node = store.nodes[i];
        let p = node.parent;
        if p == NO_PARENT {
            continue;
        }
        if node.is_dir() {
            let unexplained = cx.total[i].saturating_sub(explained[i]);
            let residual = unexplained.saturating_sub(claimed[i]);
            // Skip top-level folders of a whole drive (C:\Users and the like); a scanned folder's
            // own subfolders are fine.
            let top_of_drive =
                store.nodes[p as usize].parent == NO_PARENT && cx.child_ctx[p as usize] & ctx::DRIVE_ROOT != 0;
            let eligible = !top_of_drive
                && !is_cand[i]
                && node.flags & (flag::REPARSE | flag::SYSTEM) == 0
                && cx.ctx_of(store, i) & (ctx::PROTECTED | ctx::COVERED) == 0;
            if eligible && residual >= min {
                out.push((i as u32, residual));
                claimed[i] += residual;
            }
            claimed[p as usize] += claimed[i];
        }
        explained[p as usize] += explained[i];
    }
    out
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

    #[test]
    fn owners() {
        let dll = "Lib\\site-packages\\torch\\lib\\cublasLt64_12.dll";
        let st = build(&[
            ("Users\\bob\\miniconda3\\condabin\\conda.bat", 1000, 10, 0),
            ("Users\\bob\\miniconda3\\conda-meta\\history", 1000, 10, 0),
            ("Users\\bob\\miniconda3\\pkgs\\torch\\big.tar.bz2", 900 * MB, 900, 0),
            (
                "Users\\bob\\miniconda3\\envs\\stable_dif\\conda-meta\\history",
                100,
                480,
                0,
            ),
            (
                &format!("Users\\bob\\miniconda3\\envs\\stable_dif\\{dll}"),
                643 * MB,
                480,
                0,
            ),
            (
                "Users\\bob\\miniconda3\\envs\\pyramfit\\conda-meta\\history",
                100,
                300,
                0,
            ),
            (
                &format!("Users\\bob\\miniconda3\\envs\\pyramfit\\{dll}"),
                643 * MB,
                300,
                0,
            ),
            ("Users\\bob\\Documents\\cublasLt64_12.dll", 643 * MB, 10, 0),
            ("Users\\bob\\Tools\\Blender\\blender.exe", 50 * MB, 900, 0),
            ("Users\\bob\\Tools\\Blender\\python311.dll", 5 * MB, 900, 0),
            ("Users\\bob\\Tools\\Blender\\4.0\\datafiles\\big.dat", 900 * MB, 900, 0),
            (
                "Users\\bob\\Tools\\Blender\\resources\\app\\node_modules\\x.js",
                20 * MB,
                900,
                0,
            ),
            ("Users\\bob\\Downloads\\setup.exe", 5 * MB, 200, 0),
            ("Users\\bob\\Downloads\\helper.dll", 5 * MB, 200, 0),
            ("Users\\bob\\Downloads\\huge.iso", 900 * MB, 900, 0),
            ("Users\\bob\\proj\\py\\.venv\\pyvenv.cfg", 100, 100, 0),
            (
                "Users\\bob\\proj\\py\\.venv\\Lib\\site-packages\\numpy\\core.dll",
                30 * MB,
                100,
                0,
            ),
        ]);
        let cx = Context::compute(&st);
        let find = |p: &str| (0..st.len() as u32).find(|&i| st.path(i).replace('/', "\\") == format!("C:\\{p}"));
        let dll_nodes = [
            find(&format!("Users\\bob\\miniconda3\\envs\\stable_dif\\{dll}")).unwrap(),
            find(&format!("Users\\bob\\miniconda3\\envs\\pyramfit\\{dll}")).unwrap(),
            find("Users\\bob\\Documents\\cublasLt64_12.dll").unwrap(),
        ];
        let dups: HashMap<u32, u32> = dll_nodes.iter().map(|&n| (n, 1)).collect();
        let cands = classify(&st, &cx, &Settings::default(), &dups, NOW);
        let get = |p: &str| cands.iter().find(|c| c.path.replace('/', "\\") == format!("C:\\{p}"));

        let env_copy = get(&format!("Users\\bob\\miniconda3\\envs\\stable_dif\\{dll}")).unwrap();
        assert_eq!(
            env_copy.cats,
            Cat::InUseDuplicate.bit(),
            "in-use copy must not be Large/Old/Duplicate"
        );
        assert!(env_copy.locked);
        assert_eq!(env_copy.note.as_deref(), Some("conda env 'stable_dif'"));

        let loose = get("Users\\bob\\Documents\\cublasLt64_12.dll").unwrap();
        assert!(loose.has(Cat::Duplicate) && loose.has(Cat::Large) && !loose.locked);

        let env = get("Users\\bob\\miniconda3\\envs\\stable_dif").unwrap();
        assert!(env.has(Cat::Environment) && !env.locked);
        assert_eq!(env.size, 643 * MB + 100);
        assert!(
            get("Users\\bob\\miniconda3").is_none(),
            "the conda installation itself is not an environment"
        );
        assert!(get("Users\\bob\\miniconda3\\pkgs\\torch\\big.tar.bz2").is_none());

        assert!(
            get("Users\\bob\\Tools\\Blender\\4.0\\datafiles\\big.dat").is_none(),
            "inside an app"
        );
        assert!(get("Users\\bob\\Tools\\Blender\\resources\\app\\node_modules").is_none());
        // Downloads holds an .exe and a .dll but is the user's folder, not an app.
        assert!(get("Users\\bob\\Downloads\\huge.iso").is_some_and(|c| c.has(Cat::Large)));

        let venv = get("Users\\bob\\proj\\py\\.venv").unwrap();
        assert!(venv.has(Cat::Environment) && venv.has(Cat::DevArtifact));
        assert_eq!(venv.note.as_deref(), Some("Python venv"));
    }

    #[test]
    fn big_folders_count_each_byte_once() {
        let gb = 1024 * MB;
        let st = build(&[
            ("Users\\bob\\AppData\\Local\\Docker\\wsl\\disk.vhdx", 30 * gb, 5, 0),
            ("Users\\bob\\AppData\\Local\\Docker\\log.txt", 10 * MB, 5, 0),
            ("Users\\bob\\Data\\a\\f1", 400 * MB, 5, 0),
            ("Users\\bob\\Data\\b\\f2", 400 * MB, 5, 0),
            ("Users\\bob\\Data\\c\\f3", 400 * MB, 5, 0),
            ("Users\\bob\\Videos\\movie.mkv", 2 * gb, 5, 0),
            ("Windows\\WinSxS\\huge", 20 * gb, 5, 0),
        ]);
        let cx = Context::compute(&st);
        let cands = classify(&st, &cx, &Settings::default(), &HashMap::new(), NOW);
        let mut big: Vec<(String, u64)> = cands
            .iter()
            .filter(|c| c.has(Cat::BigFolder))
            .map(|c| (c.path.replace('/', "\\"), c.size))
            .collect();
        big.sort();
        assert_eq!(
            big,
            vec![
                ("C:\\Users\\bob\\AppData\\Local\\Docker\\wsl".to_string(), 30 * gb),
                ("C:\\Users\\bob\\Data".to_string(), 1200 * MB),
            ]
        );
        assert!(
            cands
                .iter()
                .filter(|c| c.has(Cat::BigFolder))
                .all(|c| !c.bulk && !c.locked)
        );
    }

    #[test]
    fn big_folders_in_a_folder_scan() {
        let mut st = Store::default();
        let root = st.push(NO_PARENT, "D:\\Work", 0, NOW, flag::DIR);
        let data = st.push(root, "Data", 0, NOW, flag::DIR);
        st.push(data, "a.bin", 700 * MB, NOW, 0);
        st.push(data, "b.bin", 400 * MB, NOW, 0);
        let cx = Context::compute(&st);
        let cands = classify(&st, &cx, &Settings::default(), &HashMap::new(), NOW);
        let big: Vec<(&str, u64)> = cands
            .iter()
            .filter(|c| c.has(Cat::BigFolder))
            .map(|c| (c.name(), c.size))
            .collect();
        // a.bin is Large (explained); 400 MB left is under 1 GB.
        assert!(big.is_empty());
        let s = Settings {
            large_mb: 10_000,
            ..Settings::default()
        };
        let cands = classify(&st, &cx, &s, &HashMap::new(), NOW);
        let big: Vec<(&str, u64)> = cands
            .iter()
            .filter(|c| c.has(Cat::BigFolder))
            .map(|c| (c.name(), c.size))
            .collect();
        assert_eq!(big, vec![("Data", 1100 * MB)]);
    }

    #[test]
    fn caches_tools_and_game_projects() {
        let gb = 1024 * MB;
        let hf = "Users\\hrach\\.cache\\huggingface\\hub\\models--openai--clip-vit-large-patch14";
        let lms_dll =
            "Users\\hrach\\.lmstudio\\extensions\\backends\\vendor\\win-llama-cuda12-vendor-v2\\cublasLt64_12.dll";
        let ue = "Users\\hrach\\Documents\\Unreal Projects\\TheThreshold";
        let st = build(&[
            (&format!("{hf}\\snapshots\\32bd\\model.safetensors"), 1600 * MB, 480, 0),
            (&format!("{hf}\\blobs\\a2bf730a"), 1600 * MB, 480, 0),
            ("Users\\hrach\\.cache\\pip\\http\\blob", 50 * MB, 100, 0),
            ("Users\\hrach\\AppData\\Local\\pip\\cache\\http-v2\\a", 26 * gb, 30, 0),
            ("Users\\hrach\\AppData\\Local\\Yarn\\Cache\\v6\\b", 2 * gb, 30, 0),
            ("Users\\hrach\\AppData\\Local\\NVIDIA\\DXCache\\c", 4 * gb, 1, 0),
            (lms_dll, 643 * MB, 660, 0),
            ("Users\\hrach\\Downloads\\cublasLt64_12.dll", 643 * MB, 660, 0),
            (
                "Users\\hrach\\.lmstudio\\models\\lmstudio-community\\gemma-4-12b\\model.gguf",
                7 * gb,
                30,
                0,
            ),
            ("Users\\hrach\\.expo\\expo-go\\2e9250921a", 197 * MB, 190, 0),
            ("Users\\hrach\\.expo\\state.json", 1000, 1, 0),
            (&format!("{ue}\\TheThreshold.uproject"), 5000, 40, 0),
            (
                &format!("{ue}\\Content\\Gothic_Cathedral\\Maps\\Gothic_Cathedral.umap"),
                233 * MB,
                40,
                0,
            ),
            (&format!("{ue}\\Intermediate\\Build\\x.obj"), 2 * gb, 60, 0),
            (&format!("{ue}\\DerivedDataCache\\ddc.bin"), 3 * gb, 60, 0),
            (&format!("{ue}\\Saved\\Autosaves\\a.umap"), 100 * MB, 60, 0),
            (
                "Users\\hrach\\Downloads\\Gothic_Cathedral\\Maps\\Gothic_Cathedral.umap",
                233 * MB,
                40,
                0,
            ),
            ("Users\\hrach\\Projects\\Game\\Assets\\huge.psd", 900 * MB, 900, 0),
            ("Users\\hrach\\Projects\\Game\\ProjectSettings\\x.asset", 1000, 900, 0),
            ("Users\\hrach\\Projects\\Game\\Library\\cache.bin", 5 * gb, 60, 0),
        ]);
        let cx = Context::compute(&st);
        let find = |p: &str| {
            (0..st.len() as u32)
                .find(|&i| st.path(i).replace('/', "\\") == format!("C:\\{p}"))
                .unwrap()
        };
        let ue_map = format!("{ue}\\Content\\Gothic_Cathedral\\Maps\\Gothic_Cathedral.umap");
        let dups: HashMap<u32, u32> = [
            (find(lms_dll), 1),
            (find("Users\\hrach\\Downloads\\cublasLt64_12.dll"), 1),
            (find(&ue_map), 2),
            (
                find("Users\\hrach\\Downloads\\Gothic_Cathedral\\Maps\\Gothic_Cathedral.umap"),
                2,
            ),
        ]
        .into_iter()
        .collect();
        let cands = classify(&st, &cx, &Settings::default(), &dups, NOW);
        let get = |p: &str| cands.iter().find(|c| c.path.replace('/', "\\") == format!("C:\\{p}"));

        // 1. Whole Hugging Face model folder, not its two inner copies.
        let model = get(hf).unwrap();
        assert!(model.has(Cat::Redownload) && model.bulk);
        assert_eq!(model.size, 3200 * MB);
        assert!(get(&format!("{hf}\\blobs\\a2bf730a")).is_none());
        assert!(get("Users\\hrach\\.cache\\pip").is_some_and(|c| c.has(Cat::Redownload)));
        let pip = get("Users\\hrach\\AppData\\Local\\pip\\cache").unwrap();
        assert_eq!(
            pip.cats,
            Cat::Redownload.bit(),
            "package caches are re-downloadable, not temp"
        );
        assert!(get("Users\\hrach\\AppData\\Local\\Yarn\\Cache").is_some_and(|c| c.cats == Cat::Redownload.bit()));
        // GPU shader caches stay in Temp & cache.
        assert!(get("Users\\hrach\\AppData\\Local\\NVIDIA\\DXCache").is_some_and(|c| c.cats == Cat::TempCache.bit()));
        assert!(
            get("Users\\hrach\\.lmstudio\\models\\lmstudio-community\\gemma-4-12b")
                .is_some_and(|c| c.has(Cat::Redownload))
        );
        assert!(get("Users\\hrach\\.expo\\expo-go").is_some_and(|c| c.has(Cat::Redownload)));

        // 2. LM Studio's own runtime is locked; the loose copy in Downloads is offered.
        let lms = get(lms_dll).unwrap();
        assert!(lms.locked && lms.has(Cat::InUseDuplicate));
        assert_eq!(lms.note.as_deref(), Some("tool '.lmstudio'"));
        assert!(get("Users\\hrach\\Downloads\\cublasLt64_12.dll").is_some_and(|c| c.has(Cat::Duplicate) && !c.locked));

        // 3. Unreal project: its map is locked, the Downloads copy is offered, rebuildable folders are offered.
        let map = get(&ue_map).unwrap();
        assert!(map.locked);
        assert_eq!(map.note.as_deref(), Some("Unreal project 'TheThreshold'"));
        assert!(
            get("Users\\hrach\\Downloads\\Gothic_Cathedral\\Maps\\Gothic_Cathedral.umap")
                .is_some_and(|c| c.has(Cat::Duplicate))
        );
        assert!(get(&format!("{ue}\\Intermediate")).is_some_and(|c| c.has(Cat::DevArtifact)));
        assert!(get(&format!("{ue}\\DerivedDataCache")).is_some_and(|c| c.has(Cat::DevArtifact)));
        assert!(get(&format!("{ue}\\Saved")).is_none());

        // Unity project: Library is rebuildable; assets are the project's own, not "large files".
        assert!(get("Users\\hrach\\Projects\\Game\\Library").is_some_and(|c| c.has(Cat::DevArtifact)));
        assert!(get("Users\\hrach\\Projects\\Game\\Assets\\huge.psd").is_none());
    }
}
