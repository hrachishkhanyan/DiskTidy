//! Scanning: turns a list of roots (drives or folders) into one `Store`.
//!
//! On Windows, a whole NTFS drive is read straight from its Master File Table
//! when the program runs as administrator, which takes seconds even for millions
//! of files. Everything else (no admin rights, FAT/exFAT, network drives, single
//! folders) goes through a parallel directory walk.

pub mod mft;
pub mod walk;

use crate::model::Store;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Progress {
    pub phase: Mutex<String>,
    /// Items found so far (files and folders).
    pub items: AtomicU64,
    /// Work done and total, for a progress bar when the total is known.
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub errors: AtomicU64,
}

impl Progress {
    pub fn set_phase(&self, s: impl Into<String>) {
        *self.phase.lock().unwrap() = s.into();
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
    }

    pub fn phase(&self) -> String {
        self.phase.lock().unwrap().clone()
    }

    pub fn fraction(&self) -> Option<f32> {
        let t = self.total.load(Ordering::Relaxed);
        (t > 0).then(|| (self.done.load(Ordering::Relaxed) as f32 / t as f32).min(1.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Mft,
    Walk,
}

pub struct RootReport {
    pub root: String,
    pub method: Method,
    pub elapsed: Duration,
    pub items: usize,
    /// Why the fast method was not used, if it was not.
    pub note: Option<String>,
}

pub struct ScanResult {
    pub store: Store,
    pub reports: Vec<RootReport>,
    pub errors: u64,
    pub cancelled: bool,
}

pub fn scan(roots: &[String], progress: &Progress, cancel: &AtomicBool) -> ScanResult {
    let mut store = Store::default();
    let mut reports = Vec::new();
    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let start = Instant::now();
        let mut note = None;
        let mut part = None;
        let mut method = Method::Walk;
        if let Some(letter) = drive_root_letter(root) {
            progress.set_phase(format!("Reading NTFS file table of {root}"));
            match mft::scan_drive(letter, progress, cancel) {
                Ok(s) => {
                    part = Some(s);
                    method = Method::Mft;
                }
                Err(_) if cancel.load(Ordering::Relaxed) => break,
                Err(e) => note = Some(e.to_string()),
            }
        }
        let part = match part {
            Some(p) => p,
            None => {
                progress.set_phase(format!("Scanning {root}"));
                walk::walk(root, progress, cancel)
            }
        };
        reports.push(RootReport {
            root: root.clone(),
            method,
            elapsed: start.elapsed(),
            items: part.len(),
            note,
        });
        store.append(part);
    }
    ScanResult {
        store,
        reports,
        errors: progress.errors.load(Ordering::Relaxed),
        cancelled: cancel.load(Ordering::Relaxed),
    }
}

/// Drops roots that are the same as, or inside, another root.
pub fn prune_nested_roots(roots: Vec<String>) -> Vec<String> {
    fn norm(r: &str) -> String {
        let mut s = r.replace('/', "\\");
        if cfg!(windows) {
            s = s.to_lowercase();
        }
        let trimmed = s.trim_end_matches('\\');
        format!("{trimmed}\\")
    }
    let normed: Vec<String> = roots.iter().map(|r| norm(r)).collect();
    let mut out: Vec<String> = Vec::new();
    for (i, r) in roots.iter().enumerate() {
        let inside_other = normed
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && normed[i].starts_with(o.as_str()) && (normed[i] != *o || j < i));
        if !inside_other {
            out.push(r.clone());
        }
    }
    out
}

/// `Some('C')` for a whole-drive root such as `C:\`.
pub fn drive_root_letter(root: &str) -> Option<char> {
    let b = root.as_bytes();
    if (b.len() == 2 || (b.len() == 3 && (b[2] == b'\\' || b[2] == b'/'))) && b[0].is_ascii_alphabetic() && b[1] == b':'
    {
        Some(b[0].to_ascii_uppercase() as char)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nested_roots_are_dropped() {
        let r = |v: &[&str]| super::prune_nested_roots(v.iter().map(|s| s.to_string()).collect());
        assert_eq!(r(&["C:\\", "C:\\Users\\me", "D:\\"]), vec!["C:\\", "D:\\"]);
        assert_eq!(
            r(&["C:\\Data", "C:\\Data\\", "C:\\Database"]),
            vec!["C:\\Data", "C:\\Database"]
        );
        assert_eq!(r(&["/home/a/x", "/home/a"]), vec!["/home/a"]);
    }
}
