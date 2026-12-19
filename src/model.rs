//! In-memory index of the scanned file system.
//!
//! Every file and folder is one compact `Node`. Names live in one shared string
//! arena, and full paths are rebuilt on demand by following parent links. One
//! invariant matters everywhere: a node's parent always has a smaller index than
//! the node itself, so a forward pass visits parents before children and a
//! backward pass visits children before parents.

pub const NO_PARENT: u32 = u32::MAX;

pub mod flag {
    pub const DIR: u16 = 1 << 0;
    /// Symlink, junction, mount point or other reparse point. Never traversed, never offered.
    pub const REPARSE: u16 = 1 << 1;
    pub const SYSTEM: u16 = 1 << 2;
    pub const HIDDEN: u16 = 1 << 3;
    /// File has more than one hard link: deleting one name frees no space.
    pub const HARDLINK: u16 = 1 << 4;
    /// Cloud placeholder (OneDrive etc.) or offline file: uses little or no local space.
    pub const CLOUD: u16 = 1 << 5;
    pub const READONLY: u16 = 1 << 6;
}

#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub size: u64,
    /// Last modification time, Unix seconds.
    pub mtime: i64,
    pub flags: u16,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & flag::DIR != 0
    }
}

#[derive(Default)]
pub struct Store {
    pub nodes: Vec<Node>,
    pub names: String,
}

impl Store {
    pub fn with_capacity(nodes: usize) -> Self {
        Store {
            nodes: Vec::with_capacity(nodes),
            names: String::with_capacity(nodes * 16),
        }
    }

    pub fn push(&mut self, parent: u32, name: &str, size: u64, mtime: i64, flags: u16) -> u32 {
        let idx = self.nodes.len() as u32;
        let name_off = self.names.len() as u32;
        self.names.push_str(name);
        self.nodes.push(Node {
            parent,
            name_off,
            name_len: name.len() as u32,
            size,
            mtime,
            flags,
        });
        idx
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn name(&self, i: u32) -> &str {
        let n = &self.nodes[i as usize];
        &self.names[n.name_off as usize..(n.name_off + n.name_len) as usize]
    }

    /// Full path. A root node's name is its full path, e.g. `C:\`.
    pub fn path(&self, i: u32) -> String {
        let mut chain = Vec::with_capacity(16);
        let mut cur = i;
        while cur != NO_PARENT {
            chain.push(cur);
            cur = self.nodes[cur as usize].parent;
        }
        let mut out = String::with_capacity(chain.len() * 16);
        for &c in chain.iter().rev() {
            if !out.is_empty() && !out.ends_with(['\\', '/']) {
                out.push(std::path::MAIN_SEPARATOR);
            }
            out.push_str(self.name(c));
        }
        out
    }

    /// Appends another store (whose node 0 is a root) to this one.
    pub fn append(&mut self, other: Store) {
        let node_off = self.nodes.len() as u32;
        let name_off = self.names.len() as u32;
        self.names.push_str(&other.names);
        self.nodes.extend(other.nodes.into_iter().map(|mut n| {
            if n.parent != NO_PARENT {
                n.parent += node_off;
            }
            n.name_off += name_off;
            n
        }));
    }
}

/// Windows FILETIME (100 ns ticks since 1601) to Unix seconds.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn filetime_to_unix(ft: u64) -> i64 {
    (ft / 10_000_000) as i64 - 11_644_473_600
}

/// Converts Windows file attribute bits to node flags.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn flags_from_win_attrs(attrs: u32) -> u16 {
    const READONLY: u32 = 0x1;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const DIRECTORY: u32 = 0x10;
    const REPARSE_POINT: u32 = 0x400;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x40000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x400000;
    let mut f = 0;
    if attrs & READONLY != 0 {
        f |= flag::READONLY;
    }
    if attrs & HIDDEN != 0 {
        f |= flag::HIDDEN;
    }
    if attrs & SYSTEM != 0 {
        f |= flag::SYSTEM;
    }
    if attrs & DIRECTORY != 0 {
        f |= flag::DIR;
    }
    if attrs & REPARSE_POINT != 0 {
        f |= flag::REPARSE;
    }
    if attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 {
        f |= flag::CLOUD;
    }
    f
}
