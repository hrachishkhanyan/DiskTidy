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
