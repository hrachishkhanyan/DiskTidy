//! Reads an NTFS volume's Master File Table (MFT) directly.
//!
//! The MFT holds one fixed-size record (usually 1 KiB) per file and folder:
//! name, parent folder, size, timestamps, attributes. Reading it sequentially in
//! big chunks and parsing records in parallel indexes a whole drive in seconds,
//! with no per-folder system calls. This needs read access to the raw volume
//! (`\\.\C:`), which Windows grants only to administrators.
//!
//! The parser is plain Rust over a `ReadAt` source, so it can be tested on any
//! platform against an NTFS image file.

#![cfg_attr(not(windows), allow(dead_code))]

use super::Progress;
use crate::model::{NO_PARENT, Store, filetime_to_unix, flag, flags_from_win_attrs};
use rayon::prelude::*;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

const MASK48: u64 = 0x0000_FFFF_FFFF_FFFF;
const NONE: u32 = u32::MAX;
const ROOT_REC: u32 = 5;
const FIRST_USER_REC: u32 = 16;
const CHUNK: usize = 4 << 20;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;

pub trait ReadAt: Sync {
    /// Reads exactly `buf.len()` bytes at `off`. Callers keep `off` and the length
    /// aligned to the sector size, as raw volume handles on Windows require.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl ReadAt for std::fs::File {
    #[cfg(unix)]
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, off)
    }

    #[cfg(windows)]
    fn read_at(&self, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = self.seek_read(buf, off)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            off += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
}

#[cfg(windows)]
pub fn scan_drive(letter: char, progress: &Progress, cancel: &AtomicBool) -> io::Result<Store> {
    let f = std::fs::File::open(format!(r"\\.\{letter}:")).map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            io::Error::other("fast NTFS scan needs administrator rights")
        } else {
            e
        }
    })?;
    scan_volume(&f, &format!("{letter}:\\"), progress, cancel)
}

#[cfg(not(windows))]
pub fn scan_drive(_letter: char, _progress: &Progress, _cancel: &AtomicBool) -> io::Result<Store> {
    Err(io::Error::other("fast NTFS scan is only available on Windows"))
}

#[derive(Clone, Copy, Debug)]
struct Geometry {
    sector: u64,
    cluster: u64,
    rec_size: usize,
    mft_lcn: u64,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    vcn: u64,
    lcn: Option<u64>,
    len: u64,
}

/// The MFT's own layout on disk.
struct MftMap {
    geo: Geometry,
    runs: Vec<Run>,
    size: u64,
}

/// What one MFT record contributes. Extension records (`base != NONE`) are
/// merged into their base record afterwards.
#[derive(Default)]
struct Raw {
    rec: u32,
    base: u32,
    parent: u32,
    name: Option<Box<str>>,
    /// 0 = no name yet, 1 = POSIX name, 2 = Win32 name.
    rank: u8,
    /// Count of non-DOS names, i.e. hard links.
    names: u8,
    dir: bool,
    has_size: bool,
    size: u64,
    mtime: i64,
    attrs: u32,
}

pub fn scan_volume<R: ReadAt>(r: &R, root_name: &str, progress: &Progress, cancel: &AtomicBool) -> io::Result<Store> {
    let geo = read_geometry(r)?;
    let map = read_mft_map(r, geo)?;
    let rec_size = geo.rec_size;
    let total = map.size / rec_size as u64;
    if total < FIRST_USER_REC as u64 || total > u32::MAX as u64 {
        return Err(invalid("implausible MFT size"));
    }
    progress.total.store(total, Ordering::Relaxed);
    let chunk = (CHUNK.max(geo.cluster as usize) / rec_size) * rec_size;

    // A reader thread streams the MFT in large chunks while rayon parses the previous ones.
    let mut all: Vec<Raw> = Vec::new();
    let read_result = std::thread::scope(|s| -> io::Result<()> {
        let (tx, rx) = crossbeam_channel::bounded::<io::Result<(u64, Vec<u8>)>>(3);
        let map = &map;
        s.spawn(move || {
            let mut pos = 0u64;
            while pos < map.size {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let len = chunk.min((map.size - pos) as usize);
                let item = read_mft_bytes(r, map, pos, len).map(|b| (pos, b));
                let failed = item.is_err();
                if tx.send(item).is_err() || failed {
                    break;
                }
                pos += len as u64;
            }
        });
        for item in rx {
            let (pos, mut buf) = item?;
            let first = (pos / rec_size as u64) as u32;
            let parsed: Vec<Raw> = buf
                .par_chunks_mut(rec_size)
                .enumerate()
                .filter_map(|(i, rec)| parse_record(rec, first + i as u32))
                .collect();
            progress
                .done
                .fetch_add((buf.len() / rec_size) as u64, Ordering::Relaxed);
            progress.items.fetch_add(parsed.len() as u64, Ordering::Relaxed);
            all.extend(parsed);
        }
        Ok(())
    });
    read_result?;
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    Ok(build_store(all, total as usize, root_name))
}

fn read_geometry<R: ReadAt>(r: &R) -> io::Result<Geometry> {
    // 4 KiB covers the boot sector on both 512-byte and 4 KiB sector disks.
    let mut boot = vec![0u8; 4096];
    r.read_at(0, &mut boot)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(invalid("not an NTFS volume"));
    }
    let sector = u16le(&boot, 0x0B) as u64;
    let spc_raw = boot[0x0D];
    // Values above 0x80 encode cluster sizes of 64 KiB and more as a power of two.
    let spc = if spc_raw > 0x80 {
        1u64 << (256 - spc_raw as u32)
    } else {
        spc_raw as u64
    };
    let cluster = sector * spc;
    let mft_lcn = u64le(&boot, 0x30);
    let cpr = boot[0x40] as i8;
    let rec_size = if cpr > 0 {
        cpr as u64 * cluster
    } else {
        1u64 << (-(cpr as i32))
    };
    if !sector.is_power_of_two() || sector < 512 || cluster == 0 || !(512..=65536).contains(&rec_size) {
        return Err(invalid("unexpected NTFS boot sector values"));
    }
    Ok(Geometry {
        sector,
        cluster,
        rec_size: rec_size as usize,
        mft_lcn,
    })
}

/// Finds where the MFT itself lives, from record 0 (`$MFT`).
fn read_mft_map<R: ReadAt>(r: &R, geo: Geometry) -> io::Result<MftMap> {
    let rec0_off = geo.mft_lcn * geo.cluster;
    let mut rec0 = read_aligned(r, geo.sector, rec0_off, geo.rec_size)?;
    if &rec0[0..4] != b"FILE" || !apply_fixup(&mut rec0) {
        return Err(invalid("MFT record 0 is damaged"));
    }
    let mut extents: Vec<(u64, Vec<Run>)> = Vec::new();
    let mut size = None;
    let mut attr_list = None;
    for a in attributes(&rec0) {
        let ty = u32le(a, 0);
        if ty == ATTR_DATA && a[9] == 0 && a[8] != 0 {
            let start_vcn = u64le(a, 0x10);
            if start_vcn == 0 {
                size = Some(u64le(a, 0x30));
            }
            extents.push((start_vcn, decode_runs(nonresident_runs(a), start_vcn)));
        } else if ty == ATTR_ATTRIBUTE_LIST {
            attr_list = Some(a.to_vec());
        }
    }
    let size = size.ok_or_else(|| invalid("$MFT has no data attribute"))?;

    // A very fragmented MFT keeps the rest of its run list in extension records.
    if let Some(a) = attr_list {
        let list = if a[8] == 0 {
            resident_value(&a).unwrap_or_default().to_vec()
        } else {
            let runs = decode_runs(nonresident_runs(&a), 0);
            let len = u64le(&a, 0x30) as usize;
            read_runs(r, geo, &runs, 0, len)?
        };
        let mut off = 0;
        while off + 0x1A <= list.len() {
            let ty = u32le(&list, off);
            let len = u16le(&list, off + 4) as usize;
            if len == 0 {
                break;
            }
            let name_len = list[off + 6];
            let start_vcn = u64le(&list, off + 8);
            let rec = u64le(&list, off + 0x10) & MASK48;
            if ty == ATTR_DATA && name_len == 0 && rec != 0 && !extents.iter().any(|e| e.0 == start_vcn) {
                let partial = MftMap {
                    geo,
                    runs: flatten(&extents),
                    size,
                };
                let mut ext = read_mft_bytes(r, &partial, rec * geo.rec_size as u64, geo.rec_size)?;
                if apply_fixup(&mut ext) {
                    for a in attributes(&ext) {
                        if u32le(a, 0) == ATTR_DATA && a[9] == 0 && a[8] != 0 && u64le(a, 0x10) == start_vcn {
                            extents.push((start_vcn, decode_runs(nonresident_runs(a), start_vcn)));
                        }
                    }
                }
            }
            off += len;
        }
    }
    Ok(MftMap {
        geo,
        runs: flatten(&extents),
        size,
    })
}

fn flatten(extents: &[(u64, Vec<Run>)]) -> Vec<Run> {
    let mut e: Vec<&(u64, Vec<Run>)> = extents.iter().collect();
    e.sort_by_key(|x| x.0);
    e.into_iter().flat_map(|x| x.1.iter().copied()).collect()
}

/// Reads `len` bytes starting at byte `pos` of the MFT's data.
fn read_mft_bytes<R: ReadAt>(r: &R, map: &MftMap, pos: u64, len: usize) -> io::Result<Vec<u8>> {
    read_runs(r, map.geo, &map.runs, pos, len)
}

/// Reads `len` bytes at byte offset `pos` of a non-resident stream described by `runs`.
fn read_runs<R: ReadAt>(r: &R, geo: Geometry, runs: &[Run], pos: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let p = pos + done as u64;
        let vcn = p / geo.cluster;
        let run = runs
            .iter()
            .find(|run| vcn >= run.vcn && vcn < run.vcn + run.len)
            .ok_or_else(|| invalid("MFT run list does not cover the requested range"))?;
        let run_end = (run.vcn + run.len) * geo.cluster;
        let n = ((run_end - p) as usize).min(len - done);
        if let Some(lcn) = run.lcn {
            let disk = lcn * geo.cluster + (p - run.vcn * geo.cluster);
            let bytes = read_aligned(r, geo.sector, disk, n)?;
            out[done..done + n].copy_from_slice(&bytes);
        }
        done += n;
    }
    Ok(out)
}

/// Reads `len` bytes at `off`, widening the read to sector boundaries.
fn read_aligned<R: ReadAt>(r: &R, sector: u64, off: u64, len: usize) -> io::Result<Vec<u8>> {
    let start = off / sector * sector;
    let end = (off + len as u64).div_ceil(sector) * sector;
    let mut buf = vec![0u8; (end - start) as usize];
    r.read_at(start, &mut buf)?;
    let skip = (off - start) as usize;
    if skip == 0 && buf.len() == len {
        return Ok(buf);
    }
    Ok(buf[skip..skip + len].to_vec())
}

/// Undoes NTFS's "update sequence" protection: the last two bytes of every
/// 512-byte stride were swapped out on write and are restored here.
fn apply_fixup(buf: &mut [u8]) -> bool {
    let usa_off = u16le(buf, 4) as usize;
    let usa_cnt = u16le(buf, 6) as usize;
    if usa_cnt < 2 || usa_off + usa_cnt * 2 > buf.len() {
        return false;
    }
    let usn = [buf[usa_off], buf[usa_off + 1]];
    for i in 1..usa_cnt {
        let pos = i * 512 - 2;
        if pos + 2 > buf.len() {
            break;
        }
        if buf[pos..pos + 2] != usn {
            return false;
        }
        buf[pos] = buf[usa_off + 2 * i];
        buf[pos + 1] = buf[usa_off + 2 * i + 1];
    }
    true
}

/// Iterates the attributes of a fixed-up record.
fn attributes(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    let used = (u32le(buf, 0x18) as usize).min(buf.len());
    let mut off = u16le(buf, 0x14) as usize;
    std::iter::from_fn(move || {
        if off + 16 > used {
            return None;
        }
        let ty = u32le(buf, off);
        let len = u32le(buf, off + 4) as usize;
        if ty == 0xFFFF_FFFF || len < 16 || off + len > used {
            return None;
        }
        let a = &buf[off..off + len];
        off += len;
        Some(a)
    })
}

fn resident_value(a: &[u8]) -> Option<&[u8]> {
    if a.len() < 0x18 {
        return None;
    }
    let vlen = u32le(a, 0x10) as usize;
    let voff = u16le(a, 0x14) as usize;
    a.get(voff..voff + vlen)
}

fn nonresident_runs(a: &[u8]) -> &[u8] {
    if a.len() < 0x40 {
        return &[];
    }
    let off = u16le(a, 0x20) as usize;
    a.get(off..).unwrap_or(&[])
}

fn decode_runs(data: &[u8], start_vcn: u64) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut i = 0;
    let mut lcn: i64 = 0;
    let mut vcn = start_vcn;
    while i < data.len() {
        let h = data[i];
        if h == 0 {
            break;
        }
        let len_size = (h & 0x0F) as usize;
        let off_size = (h >> 4) as usize;
        i += 1;
        if len_size == 0 || len_size > 8 || off_size > 8 || i + len_size + off_size > data.len() {
            break;
        }
        let mut len = 0u64;
        for k in 0..len_size {
            len |= (data[i + k] as u64) << (8 * k);
        }
        i += len_size;
        let run_lcn = if off_size == 0 {
            None // sparse run
        } else {
            let mut off = 0i64;
            for k in 0..off_size {
                off |= (data[i + k] as i64) << (8 * k);
            }
            // sign-extend
            let shift = 64 - 8 * off_size as u32;
            off = (off << shift) >> shift;
            lcn += off;
            Some(lcn as u64)
        };
        i += off_size;
        runs.push(Run { vcn, lcn: run_lcn, len });
        vcn += len;
    }
    runs
}

fn parse_record(buf: &mut [u8], rec: u32) -> Option<Raw> {
    if buf.len() < 0x30 || &buf[0..4] != b"FILE" || !apply_fixup(buf) {
        return None;
    }
    let hdr_flags = u16le(buf, 0x16);
    if hdr_flags & 0x01 == 0 {
        return None; // record not in use
    }
    let base = u64le(buf, 0x20) & MASK48;
    let mut r = Raw {
        rec,
        base: if base == 0 { NONE } else { base as u32 },
        parent: NONE,
        dir: hdr_flags & 0x02 != 0,
        ..Default::default()
    };
    for a in attributes(buf) {
        let ty = u32le(a, 0);
        let nonres = a[8] != 0;
        let name_len = a[9];
        match ty {
            ATTR_STANDARD_INFORMATION if !nonres => {
                if let Some(v) = resident_value(a).filter(|v| v.len() >= 36) {
                    r.mtime = filetime_to_unix(u64le(v, 8));
                    r.attrs = u32le(v, 32);
                }
            }
            ATTR_FILE_NAME if !nonres => {
                let Some(v) = resident_value(a).filter(|v| v.len() >= 0x42) else {
                    continue;
                };
                let namespace = v[0x41];
                if namespace == 2 {
                    continue; // DOS 8.3 alias
                }
                r.names = r.names.saturating_add(1);
                let rank = if namespace == 0 { 1 } else { 2 };
                let nlen = v[0x40] as usize;
                if rank > r.rank && 0x42 + nlen * 2 <= v.len() {
                    let units = (0..nlen).map(|k| u16le(v, 0x42 + 2 * k));
                    let name: String = char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect();
                    r.name = Some(name.into_boxed_str());
                    r.parent = (u64le(v, 0) & MASK48) as u32;
                    r.rank = rank;
                }
            }
            ATTR_DATA if name_len == 0 => {
                if !nonres {
                    if let Some(v) = resident_value(a) {
                        r.size = v.len() as u64;
                        r.has_size = true;
                    }
                } else if a.len() >= 0x38 && u64le(a, 0x10) == 0 {
                    r.size = u64le(a, 0x30);
                    r.has_size = true;
                }
            }
            _ => {}
        }
    }
    Some(r)
}

/// Merges extension records, drops system metafiles and orphans, and lays the
/// nodes out so that every parent comes before its children.
fn build_store(mut all: Vec<Raw>, total: usize, root_name: &str) -> Store {
    let mut slot = vec![NONE; total];
    for (i, r) in all.iter().enumerate() {
        slot[r.rec as usize] = i as u32;
    }

    // Fold extension records into their base records.
    let mut merges = Vec::new();
    for (i, r) in all.iter().enumerate() {
        if r.base != NONE && (r.base as usize) < total && slot[r.base as usize] != NONE {
            merges.push((i, slot[r.base as usize] as usize));
        }
    }
    for (ext, base) in merges {
        let e = std::mem::take(&mut all[ext]);
        let b = &mut all[base];
        b.names = b.names.saturating_add(e.names);
        if e.rank > b.rank {
            b.rank = e.rank;
            b.name = e.name;
            b.parent = e.parent;
        }
        if e.has_size && !b.has_size {
            b.size = e.size;
            b.has_size = true;
        }
    }

    // Depth of each record below the root, or BAD if it does not hang off the root.
    const UNKNOWN: u32 = u32::MAX;
    const BAD: u32 = u32::MAX - 1;
    let mut depth = vec![UNKNOWN; all.len()];
    let root_i = slot.get(ROOT_REC as usize).copied().unwrap_or(NONE);
    if root_i != NONE {
        depth[root_i as usize] = 0;
    }
    let mut stack = Vec::new();
    for start in 0..all.len() {
        let mut cur = start;
        let result = loop {
            if depth[cur] != UNKNOWN {
                break depth[cur];
            }
            let r = &all[cur];
            if r.base != NONE || r.name.is_none() || r.rec < FIRST_USER_REC || stack.len() > 4096 {
                break BAD;
            }
            let p = r.parent;
            if p as usize >= total || slot[p as usize] == NONE {
                break BAD;
            }
            let pi = slot[p as usize] as usize;
            if !all[pi].dir || pi == cur {
                break BAD;
            }
            stack.push(cur);
            cur = pi;
        };
        let mut d = result;
        while let Some(c) = stack.pop() {
            d = if d >= BAD { BAD } else { d + 1 };
            depth[c] = d;
        }
    }

    // Counting sort by depth keeps parents ahead of children.
    let max_depth = depth.iter().copied().filter(|&d| d < BAD).max().unwrap_or(0) as usize;
    let mut buckets = vec![0usize; max_depth + 2];
    for &d in &depth {
        if d < BAD {
            buckets[d as usize + 1] += 1;
        }
    }
    for i in 1..buckets.len() {
        buckets[i] += buckets[i - 1];
    }
    let kept = buckets[max_depth + 1];
    let mut order = vec![0u32; kept];
    for (i, &d) in depth.iter().enumerate() {
        if d < BAD {
            order[buckets[d as usize]] = i as u32;
            buckets[d as usize] += 1;
        }
    }

    let mut store = Store::with_capacity(kept);
    let mut new_idx = vec![NO_PARENT; all.len()];
    for &i in &order {
        let r = &all[i as usize];
        let mut flags = flags_from_win_attrs(r.attrs) & !flag::DIR;
        if r.dir {
            flags |= flag::DIR;
        } else if r.names > 1 {
            flags |= flag::HARDLINK;
        }
        let size = if r.dir { 0 } else { r.size };
        let idx = if i == root_i {
            store.push(NO_PARENT, root_name, 0, r.mtime, flag::DIR)
        } else {
            let p = new_idx[slot[r.parent as usize] as usize];
            store.push(p, r.name.as_deref().unwrap_or(""), size, r.mtime, flags)
        };
        new_idx[i as usize] = idx;
    }
    store
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_list_decoding() {
        // 0x21: 1-byte length, 2-byte offset. Second run goes backwards (negative offset).
        let data = [0x21, 0x10, 0x00, 0x01, 0x21, 0x08, 0x00, 0xFF, 0x01, 0x05, 0x00];
        let runs = decode_runs(&data, 0);
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].vcn, runs[0].lcn, runs[0].len), (0, Some(0x100), 0x10));
        assert_eq!((runs[1].vcn, runs[1].lcn, runs[1].len), (0x10, Some(0x100 - 0x100), 8));
        assert_eq!((runs[2].vcn, runs[2].lcn, runs[2].len), (0x18, None, 5));
    }

    /// Set NTFS_TEST_IMAGE to an image built with mkntfs/ntfscp to run this.
    #[test]
    fn scan_image_if_available() {
        let Ok(path) = std::env::var("NTFS_TEST_IMAGE") else {
            return;
        };
        let f = std::fs::File::open(path).unwrap();
        let p = Progress::default();
        let t = std::time::Instant::now();
        let store = scan_volume(&f, "X:\\", &p, &AtomicBool::new(false)).unwrap();
        println!("{} nodes in {:?}", store.len(), t.elapsed());
        for i in 0..store.len() as u32 {
            let n = store.nodes[i as usize];
            if store.len() < 5000 {
                println!(
                    "{:>10} {} {}",
                    n.size,
                    if n.is_dir() { "D" } else { " " },
                    store.path(i)
                );
            }
            if n.parent != NO_PARENT {
                assert!(n.parent < i);
            }
        }
        assert!(store.len() > 1);
    }
}
