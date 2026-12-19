//! Duplicate finder. Narrows down in three cheap-to-expensive steps:
//! same size, then same hash of the first and last 64 KiB, then same hash of
//! the whole file. Only files that survive a step are read in the next one.

use crate::model::Store;
use crate::scan::Progress;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use xxhash_rust::xxh3::{Xxh3, xxh3_128};

const EDGE: u64 = 64 * 1024;

/// Returns node -> group id. Group ids start at 1, ordered by space wasted (largest first).
pub fn find(store: &Store, eligible: &[u32], progress: &Progress, cancel: &AtomicBool) -> HashMap<u32, u32> {
    let mut by_size: HashMap<u64, Vec<u32>> = HashMap::new();
    for &i in eligible {
        by_size.entry(store.nodes[i as usize].size).or_default().push(i);
    }
    let groups: Vec<Vec<u32>> = by_size.into_values().filter(|g| g.len() > 1).collect();

    // Step 1b: the same file can appear under several names (hard links, e.g. conda's
    // package cache, or a folder scanned twice). Removing one such name frees nothing and
    // may remove the only real copy, so drop hard-linked files and keep one entry per file.
    progress.set_phase("Looking for duplicates: checking file identity");
    let candidates: Vec<u32> = groups.iter().flatten().copied().collect();
    let ids: Vec<(u32, Option<FileId>)> = candidates.par_iter().map(|&i| (i, file_id(&store.path(i)))).collect();
    let mut seen = std::collections::HashSet::new();
    let mut by_size: HashMap<u64, Vec<u32>> = HashMap::new();
    for (i, id) in ids {
        let Some(id) = id else { continue };
        if id.links > 1 || !seen.insert((id.volume, id.index)) {
            continue;
        }
        by_size.entry(store.nodes[i as usize].size).or_default().push(i);
    }
    let groups: Vec<Vec<u32>> = by_size.into_values().filter(|g| g.len() > 1).collect();

    // Step 2: hash the edges of each file.
    let candidates: Vec<u32> = groups.iter().flatten().copied().collect();
    progress.set_phase("Looking for duplicates: quick check");
    progress.total.store(candidates.len() as u64, Ordering::Relaxed);
    let edge_hashes: Vec<(u32, Option<u128>)> = candidates
        .par_iter()
        .map(|&i| {
            let h = if cancel.load(Ordering::Relaxed) {
                None
            } else {
                edge_hash(&store.path(i), store.nodes[i as usize].size)
            };
            progress.done.fetch_add(1, Ordering::Relaxed);
            (i, h)
        })
        .collect();
    let groups = regroup(store, edge_hashes);

    // Step 3: hash whole files where the edges did not already cover all of it.
    let candidates: Vec<u32> = groups.iter().flatten().copied().collect();
    let bytes: u64 = candidates.iter().map(|&i| store.nodes[i as usize].size).sum();
    progress.set_phase("Looking for duplicates: comparing contents");
    progress.total.store(bytes.max(1), Ordering::Relaxed);
    let full_hashes: Vec<(u32, Option<u128>)> = candidates
        .par_iter()
        .map(|&i| {
            let size = store.nodes[i as usize].size;
            let h = if cancel.load(Ordering::Relaxed) {
                None
            } else if size <= 2 * EDGE {
                progress.done.fetch_add(size, Ordering::Relaxed);
                Some(0) // the edge hash already read the whole file
            } else {
                full_hash(&store.path(i), progress, cancel)
            };
            (i, h)
        })
        .collect();
    if cancel.load(Ordering::Relaxed) {
        return HashMap::new();
    }
    let mut groups = regroup(store, full_hashes);

    groups.sort_by_key(|g| std::cmp::Reverse(store.nodes[g[0] as usize].size * (g.len() as u64 - 1)));
    let mut out = HashMap::new();
    for (gid, g) in groups.iter().enumerate() {
        for &i in g {
            out.insert(i, gid as u32 + 1);
        }
    }
    out
}

/// Groups by (size, hash); unreadable files (None) drop out.
fn regroup(store: &Store, hashes: Vec<(u32, Option<u128>)>) -> Vec<Vec<u32>> {
    let mut m: HashMap<(u64, u128), Vec<u32>> = HashMap::new();
    for (i, h) in hashes {
        if let Some(h) = h {
            m.entry((store.nodes[i as usize].size, h)).or_default().push(i);
        }
    }
    m.into_values().filter(|g| g.len() > 1).collect()
}

fn edge_hash(path: &str, size: u64) -> Option<u128> {
    let mut f = File::open(path).ok()?;
    if size <= 2 * EDGE {
        let mut buf = Vec::with_capacity(size as usize);
        f.read_to_end(&mut buf).ok()?;
        return Some(xxh3_128(&buf));
    }
    let mut buf = vec![0u8; 2 * EDGE as usize];
    f.read_exact(&mut buf[..EDGE as usize]).ok()?;
    f.seek(SeekFrom::Start(size - EDGE)).ok()?;
    f.read_exact(&mut buf[EDGE as usize..]).ok()?;
    Some(xxh3_128(&buf))
}

fn full_hash(path: &str, progress: &Progress, cancel: &AtomicBool) -> Option<u128> {
    let mut f = File::open(path).ok()?;
    let mut h = Xxh3::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        progress.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    Some(h.digest128())
}

struct FileId {
    volume: u64,
    index: u64,
    links: u32,
}

#[cfg(windows)]
fn file_id(path: &str) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let f = File::open(path).ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) };
    (ok != 0).then_some(FileId {
        volume: info.dwVolumeSerialNumber as u64,
        index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        links: info.nNumberOfLinks,
    })
}

#[cfg(unix)]
fn file_id(path: &str) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path).ok()?;
    Some(FileId {
        volume: md.dev(),
        index: md.ino(),
        links: md.nlink() as u32,
    })
}

#[cfg(test)]
mod tests {
    use crate::analyze::{Context, Settings, dup_eligible};
    use crate::scan::{Progress, walk};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn real_copies_only() {
        let dir = std::env::temp_dir().join(format!("disktidy-dupes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..3 << 20).map(|i: u32| (i * 7 % 251) as u8).collect();
        std::fs::write(dir.join("a.bin"), &data).unwrap();
        std::fs::write(dir.join("copy.bin"), &data).unwrap();
        std::fs::hard_link(dir.join("a.bin"), dir.join("link.bin")).unwrap();
        let other: Vec<u8> = data.iter().map(|b| b ^ 1).collect();
        std::fs::write(dir.join("twin1.bin"), &other).unwrap();
        std::fs::write(dir.join("twin2.bin"), &other).unwrap();

        // Scan the same folder twice, as if it had been added on top of its drive.
        let (p, c) = (Progress::default(), AtomicBool::new(false));
        let root = dir.to_string_lossy().into_owned();
        let mut store = walk::walk(&root, &p, &c);
        store.append(walk::walk(&root, &p, &c));
        let cx = Context::compute(&store);
        let mut s = Settings::default();
        s.include_app_data = true;
        // Let the hard-linked names through the scan flags so the identity check is what stops them.
        for n in &mut store.nodes {
            n.flags &= !crate::model::flag::HARDLINK;
        }
        let eligible = dup_eligible(&store, &cx, &s);
        let found = super::find(&store, &eligible, &p, &c);
        let mut names: Vec<String> = found.keys().map(|&i| store.name(i).to_string()).collect();
        names.sort();
        std::fs::remove_dir_all(&dir).unwrap();
        // a.bin and link.bin are one file with two names, so neither counts and copy.bin has no
        // twin left. The twins are found once each, although the folder was scanned twice.
        assert_eq!(names, vec!["twin1.bin", "twin2.bin"]);
    }
}
