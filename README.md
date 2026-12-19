# DiskTidy

A fast Windows disk cleaner. It scans whole drives, lists files and folders that are
probably safe to remove, and removes only what you tick after you review the list.

## What it finds

| Category | What it is | Default rule |
|---|---|---|
| Large files | Big files anywhere in your own folders | 500 MB or more |
| Old files | Files nobody has changed in a long time | Not modified for 365 days and 50 MB or more |
| Duplicates | Files with identical content (compared byte-for-byte via hashes) | 1 MB or more |
| Temp & cache | Items in `AppData\Local\Temp`, browser and app caches (Chrome, Edge, Teams, VS Code, ...) | Temp items older than 2 days |
| Old downloads | Installers, disk images and archives in `Downloads` | Older than 90 days |
| Dev build folders | `node_modules`, Rust `target`, Python `venv`/`__pycache__`, .NET `bin`/`obj`, `.next`, ... | Project untouched for 30 days |
| Logs & crash dumps | `.dmp` crash dumps, `CrashDumps` folders, large old `.log` files | Logs older than 30 days and 1 MB or more |

All rules can be changed in the left panel; the list updates instantly without rescanning.

## Safety

- Nothing is removed until you tick items and confirm in a dialog that lists them.
- By default items go to the **Recycle Bin**. Ticking **Delete permanently (skip Recycle Bin)**
  erases them instead; the confirmation then turns red and says it cannot be undone. The box
  unticks itself after each removal.
- If an item is too big for the Recycle Bin, Windows asks before deleting it permanently.
- Never offered: `Windows`, `Program Files`, `ProgramData`, `$Recycle.Bin`,
  `System Volume Information`, `Recovery`, other system folders, files with the System attribute
  (page file, hibernation file), cloud-only OneDrive files, hard-linked files, symlinks and
  junctions. Every path is checked again right before removal.
- `AppData` is left out of the large/old/duplicate rules unless you turn it on, because
  programs keep their data there (for example Docker's and WSL's virtual disks).
- "Tick extra duplicate copies" keeps the oldest copy of each group. The confirmation warns
  you if every copy of a group is ticked.

## Speed

Run as administrator (there is a **Restart as administrator** button) and each NTFS drive is
read straight from its Master File Table, the way WizTree does it: no folder-by-folder listing,
just one big sequential read parsed on all CPU cores. In testing, parsing ran at about 1.5
million files per second. Without admin rights, or for FAT/exFAT drives and single folders,
DiskTidy walks folders in parallel instead, which is slower but still quick.

Duplicate detection runs after the scan: it groups files by size, then compares a hash of
the first and last 64 KB, and only reads whole files when those match.

## Usage tips

- Double-click a name (or right-click, **Show in folder**) to open it in Explorer.
- Click column headers to sort. Type in **Filter** to search paths.
- Space from the Recycle Bin is freed only when you empty it.

## Building

Requires Rust 1.88 or newer.

```bash
cargo build --release
```

From Linux, cross-compile with MinGW:

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

The NTFS reader can be tested on any OS against an NTFS image (made with `mkntfs`):

```bash
NTFS_TEST_IMAGE=/path/to/ntfs.img cargo test --release scan_image -- --nocapture
```

## Code layout

- `src/scan/mft.rs`: raw NTFS Master File Table reader
- `src/scan/walk.rs`: parallel folder walk (fallback)
- `src/analyze.rs`: the rules that decide what is offered and why
- `src/dupes.rs`: duplicate finder
- `src/delete.rs`: Recycle Bin and permanent removal, with a last-moment safety check
- `src/app.rs`: the window
