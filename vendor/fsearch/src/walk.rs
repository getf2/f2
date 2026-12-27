//! Parallel whole-disk enumeration with getattrlistbulk(2).
//!
//! One syscall returns hundreds of entries with name, type, size, mtime and
//! flags already attached, so there is no per-file stat. Directories fan out
//! over a rayon pool; mount points are not crossed, firmlinks are (that is
//! how /Users etc. on the data volume appear under / exactly once).

use rayon::Scope;
use std::cell::RefCell;
use std::ffi::CString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const NONE: u32 = u32::MAX;

/// Folders never to open: set when the daemon runs without Full Disk
/// Access, where opening a consent-gated folder (Downloads, Desktop, ...)
/// pops a privacy prompt and blocks the call until someone answers it.
pub static SKIP: std::sync::OnceLock<Vec<Vec<u8>>> = std::sync::OnceLock::new();

/// Folders a scan was refused (EPERM): without Full Disk Access macOS also
/// silently denies some, like ~/Library/Mail. Recorded only while paths are
/// tracked, i.e. while SKIP is set.
pub static DENIED: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Entries the first run's whole-disk crawl has listed so far.
pub static LISTED: AtomicUsize = AtomicUsize::new(0);

/// Work a search is waiting on (listing or reading one folder): while any
/// runs, background work (the whole-disk crawl, content builds) waits in
/// `yield_to_searches`, so the search gets the cores and the kernel to
/// itself (they are bound by the same per-file kernel costs).
static HOLD: AtomicUsize = AtomicUsize::new(0);

/// Holds background work off while it lives (see `HOLD`).
pub struct Hold(());

impl Hold {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Hold {
        HOLD.fetch_add(1, Ordering::Relaxed);
        Hold(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        HOLD.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Background work's turn: wait while a `Hold` lives, but at most 2 s, so
/// searches back to back never stall it for good.
pub fn yield_to_searches() {
    let t = std::time::Instant::now();
    while HOLD.load(Ordering::Relaxed) > 0 && t.elapsed() < std::time::Duration::from_secs(2) {
        std::thread::sleep(std::time::Duration::from_micros(500));
    }
}

pub fn blocked(path: &[u8]) -> bool {
    SKIP.get().is_some_and(|v| v.iter().any(|s| path.starts_with(s) && (path.len() == s.len() || path[s.len()] == b'/')))
}

const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const DIR_MNTSTATUS_TRIGGER: u32 = 0x2;
const SF_FIRMLINK: u32 = 0x0080_0000;

pub const KIND_FILE: u8 = 0;
pub const KIND_DIR: u8 = 1;
pub const KIND_LINK: u8 = 2;
pub const KIND_OTHER: u8 = 3;

/// Entry flag bit: UF_HIDDEN set by the Finder.
pub const FLAG_HIDDEN: u8 = 1 << 2;
/// Directory that is a mount point we did not descend into.
pub const FLAG_MOUNT: u8 = 1 << 3;
/// Only while a listing is parsed: a directory its parent reports empty.
/// Firmlinks report 0 too (their entries live on the data volume), so they
/// never get it; grafts (MobileAsset images) do, so `finish_dir` checks.
const MAYBE_EMPTY: u8 = 1 << 7;

#[derive(Clone, Copy)]
pub struct RawEnt {
    pub name_off: u32,
    pub name_len: u16,
    /// kind in the low 2 bits, FLAG_* above.
    pub kind: u8,
    /// Its length; a hard-linked file's, shared among its names.
    pub size: u64,
    pub mtime: u32,
    /// Temp id of the listing for this directory, or NONE.
    pub child: u32,
}

#[derive(Default)]
pub struct Listing {
    pub id: u32,
    pub names: Vec<u8>,
    pub ents: Vec<RawEnt>,
}

struct Ctx {
    next_id: AtomicU32,
    out: Vec<Mutex<Vec<Listing>>>,
    /// The whole-disk crawl: counts LISTED, yields to searches.
    disk: bool,
}

thread_local! {
    static BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 256 * 1024]);
}

/// Scan `root` recursively. Listing id 0 is `root` itself.
pub fn scan(root: &[u8], threads: usize) -> Vec<Listing> {
    scan_with(root, threads, false)
}

/// The first run's crawl of the whole disk (see `LISTED`, `HOLD`).
pub fn scan_disk(threads: usize) -> Vec<Listing> {
    scan_with(b"/", threads, true)
}

fn scan_with(root: &[u8], threads: usize, disk: bool) -> Vec<Listing> {
    scan_from(root, threads, disk, true)
}

/// (Finder2) `scan`, of a folder someone is looking at (on another disk,
/// say): what `SKIP` holds is opened too, as a prompt there is theirs to
/// answer (they opened the folder), and refusals aren't put in `DENIED`.
pub fn scan_open(root: &[u8], threads: usize) -> Vec<Listing> {
    scan_from(root, threads, false, false)
}

fn scan_from(root: &[u8], threads: usize, disk: bool, guarded: bool) -> Vec<Listing> {
    raise_fd_limit();
    let fd = if guarded && blocked(root) { -1 } else { CString::new(root).map_or(-1, |c| unsafe { libc::open(c.as_ptr(), OPEN_DIR) }) };
    // Paths are only tracked when there is something to skip.
    let path = (guarded && SKIP.get().is_some_and(|v| !v.is_empty())).then(|| root.to_vec());
    let mut l = Listing { id: 0, names: Vec::new(), ents: Vec::new() };
    if fd >= 0 {
        if disk {
            yield_to_searches();
        }
        list_fd(fd, &mut l, None);
    }
    // A folder holding no folder (most new ones) needs no pool: its threads
    // cost ~120 us of CPU a scan, most of what a burst of new folders costs.
    if !l.ents.iter().any(|e| e.kind & 3 == KIND_DIR && e.kind & FLAG_MOUNT == 0) {
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        for e in &mut l.ents {
            e.kind &= !MAYBE_EMPTY;
        }
        if disk {
            LISTED.fetch_add(l.ents.len(), Ordering::Relaxed);
        }
        return vec![l];
    }
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).start_handler(|_| crate::no_materialize()).build().unwrap();
    let ctx = Ctx { next_id: AtomicU32::new(1), out: (0..threads + 1).map(|_| Mutex::new(Vec::new())).collect(), disk };
    pool.scope(|s| descend(s, fd, path, l, &ctx));
    let parts: Vec<Vec<Listing>> = ctx.out.into_iter().map(|m| m.into_inner().unwrap()).collect();
    let mut out = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for p in parts {
        out.extend(p);
    }
    out
}

fn raise_fd_limit() {
    let mut r: libc::rlimit = unsafe { std::mem::zeroed() };
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) };
    r.rlim_cur = r.rlim_max.min(65536);
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &r) };
}

/// List a single directory (no recursion). Subdirectories come back with
/// `child == NONE`. Used by the live updater.
pub fn list_one(path: &[u8]) -> Option<Listing> {
    if blocked(path) {
        return None;
    }
    list_open(path)
}

/// (Finder2) `list_one`, of a folder someone is looking at: one `SKIP`
/// holds too (see `scan_open`).
pub fn list_open(path: &[u8]) -> Option<Listing> {
    list_noting(path, &mut Noting { dates: false, all: Vec::new() })
}

/// (Finder2) A folder in a folder that's listed, noted to tell it from
/// another of the same name.
pub struct Within {
    /// Its place in the listing.
    pub at: u32,
    pub inode: u64,
    /// (With `dates`:) when it was renamed, or something else about it
    /// changed (its ctime), if that's later than what's in it did (its
    /// mtime); or 0.
    pub changed: u32,
    /// And whether that was it being moved here from another folder.
    pub came: bool,
}

/// (Finder2) `list_one`, noting its folders too, in the listing's order.
pub fn list_folders(path: &[u8], dates: bool) -> Option<(Listing, Vec<Within>)> {
    let mut folders = Noting { dates, all: Vec::new() };
    if blocked(path) { None } else { list_noting(path, &mut folders).map(|l| (l, folders.all)) }
}

struct Noting {
    dates: bool,
    all: Vec<Within>,
}

fn list_noting(path: &[u8], folders: &mut Noting) -> Option<Listing> {
    let mut l = Listing { id: 0, names: Vec::new(), ents: Vec::new() };
    if !list_into(path, &mut l, Some(folders)) {
        return None;
    }
    for e in &mut l.ents {
        e.kind &= !MAYBE_EMPTY;
    }
    Some(l)
}

// O_NOFOLLOW only checks the last component of a full path; O_NOFOLLOW_ANY
// refuses a link anywhere in it. It needs macOS 11, so Apple Silicon only.
#[cfg(target_arch = "aarch64")]
pub(crate) const NOFOLLOW: i32 = libc::O_NOFOLLOW_ANY;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) const NOFOLLOW: i32 = libc::O_NOFOLLOW;

const OPEN_DIR: i32 = libc::O_RDONLY | libc::O_DIRECTORY | NOFOLLOW | libc::O_CLOEXEC;

/// Directory fd shared by the tasks that still need to openat() a child.
struct Fd(i32);
impl Drop for Fd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

// Children are opened with openat() relative to the parent's fd, so paths
// never get rebuilt and PATH_MAX never bites. Measured on this Mac: open() +
// close() is ~19us per directory (two Endpoint Security clients tax every
// open), getattrlistbulk ~14us; past ~8 threads the kernel side stops scaling.
// 18% of directories are empty: those the parent's listing already says
// so (rechecked with one lookup) are never opened.
fn finish_dir<'s>(s: &Scope<'s>, fd: i32, path: Option<Vec<u8>>, id: u32, ctx: &'s Ctx) {
    let mut l = Listing { id, names: Vec::new(), ents: Vec::new() };
    if fd < 0 {
        push(l, ctx);
        return;
    }
    if ctx.disk {
        yield_to_searches();
    }
    list_fd(fd, &mut l, None);
    descend(s, fd, path, l, ctx);
}

/// Push `l`, the listing of `fd`, and scan its folders.
fn descend<'s>(s: &Scope<'s>, fd: i32, path: Option<Vec<u8>>, mut l: Listing, ctx: &'s Ctx) {
    let me = std::sync::Arc::new(Fd(fd));
    let mut kids = Vec::new();
    let mut empty = Vec::new();
    for e in l.ents.iter_mut() {
        let maybe_empty = e.kind & MAYBE_EMPTY != 0;
        e.kind &= !MAYBE_EMPTY;
        if e.kind & 3 == KIND_DIR && e.kind & FLAG_MOUNT == 0 {
            let name = &l.names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
            let child_path = path.as_ref().map(|p| crate::live::join(p, name));
            if child_path.as_deref().is_some_and(blocked) {
                continue;
            }
            e.child = ctx.next_id.fetch_add(1, Ordering::Relaxed);
            let name = CString::new(name).unwrap_or_default();
            // (With paths tracked, opening is how refusals get recorded.)
            if maybe_empty && child_path.is_none() && entry_count(fd, &name) == Some(0) {
                empty.push(e.child);
            } else {
                kids.push((name, e.child, child_path));
            }
        }
    }
    push(l, ctx);
    for id in empty {
        push(Listing { id, names: Vec::new(), ents: Vec::new() }, ctx);
    }
    for (name, cid, child_path) in kids {
        let parent = me.clone();
        s.spawn(move |s| {
            let fd = unsafe { libc::openat(parent.0, name.as_ptr(), OPEN_DIR) };
            drop(parent);
            if fd < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
                && let Some(p) = &child_path
            {
                DENIED.lock().unwrap().push(p.clone());
            }
            finish_dir(s, fd, child_path, cid, ctx);
        });
    }
}

/// Entries in the directory `name` (in `dir`) resolves to.
fn entry_count(dir: i32, name: &CString) -> Option<u32> {
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    al.dirattr = libc::ATTR_DIR_ENTRYCOUNT;
    let mut b = [0u32; 2];
    let r = unsafe { libc::getattrlistat(dir, name.as_ptr(), (&raw mut al).cast(), b.as_mut_ptr().cast(), 8, libc::FSOPT_NOFOLLOW as _) };
    (r == 0).then_some(b[1])
}

/// Is the folder at `path` a mount point, as a listing of its parent flags
/// one (FLAG_MOUNT)?
pub fn is_mount(path: &[u8]) -> bool {
    let Ok(c) = CString::new(path) else { return false };
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    al.dirattr = libc::ATTR_DIR_MOUNTSTATUS;
    let mut b = [0u32; 2];
    let r = unsafe { libc::getattrlist(c.as_ptr(), (&raw mut al).cast(), b.as_mut_ptr().cast(), 8, libc::FSOPT_NOFOLLOW as _) };
    r == 0 && b[1] & (libc::DIR_MNTSTATUS_MNTPOINT | DIR_MNTSTATUS_TRIGGER) != 0
}

fn push(l: Listing, ctx: &Ctx) {
    if ctx.disk {
        LISTED.fetch_add(l.ents.len(), Ordering::Relaxed);
    }
    let slot = rayon::current_thread_index().unwrap_or(ctx.out.len() - 1);
    ctx.out[slot].lock().unwrap().push(l);
}

fn rd32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

fn rd64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

/// Returns false if the directory could not be opened.
fn list_into(path: &[u8], l: &mut Listing, folders: Option<&mut Noting>) -> bool {
    let Ok(cpath) = CString::new(path) else { return false };
    let fd = unsafe { libc::open(cpath.as_ptr(), OPEN_DIR) };
    if fd < 0 {
        return false;
    }
    list_fd(fd, l, folders);
    unsafe { libc::close(fd) };
    true
}

fn list_fd(fd: i32, l: &mut Listing, mut folders: Option<&mut Noting>) {
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    al.commonattr =
        libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_NAME | ATTR_CMN_ERROR | libc::ATTR_CMN_OBJTYPE | libc::ATTR_CMN_MODTIME | libc::ATTR_CMN_FLAGS;
    if let Some(f) = &folders {
        al.commonattr |= libc::ATTR_CMN_FILEID | if f.dates { libc::ATTR_CMN_CHGTIME | libc::ATTR_CMN_ADDEDTIME } else { 0 };
    }
    al.dirattr = libc::ATTR_DIR_ENTRYCOUNT | libc::ATTR_DIR_MOUNTSTATUS;
    al.fileattr = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH;
    BUF.with_borrow_mut(|buf| {
        loop {
            let n = unsafe { libc::getattrlistbulk(fd, &mut al as *mut _ as *mut libc::c_void, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
            if n <= 0 {
                break;
            }
            // Size the listing exactly: 8M entries' worth of growth slack
            // would be ~150 MB at the scan's peak.
            let (mut p, mut bytes) = (0usize, 0usize);
            for _ in 0..n {
                let (b, common) = (&buf[p..], rd32(buf, p + 4));
                if common & libc::ATTR_CMN_NAME != 0 {
                    let f = if common & ATTR_CMN_ERROR != 0 { 28 } else { 24 };
                    bytes += (rd32(b, f + 4) as usize).saturating_sub(1);
                }
                p += rd32(b, 0) as usize;
            }
            l.ents.reserve_exact(n as usize);
            l.names.reserve_exact(bytes);
            let mut p = 0usize;
            for _ in 0..n {
                let len = rd32(buf, p) as usize;
                parse_entry(&buf[p..p + len], l, folders.as_deref_mut());
                p += len;
            }
        }
    });
}

fn parse_entry(b: &[u8], l: &mut Listing, folders: Option<&mut Noting>) {
    let common = rd32(b, 4);
    let dirattr = rd32(b, 12);
    let fileattr = rd32(b, 16);
    let mut f = 24;
    if common & ATTR_CMN_ERROR != 0 {
        f += 4;
    }
    if common & libc::ATTR_CMN_NAME == 0 {
        return;
    }
    let off = rd32(b, f) as i32 as isize;
    let nlen = rd32(b, f + 4) as usize;
    let start = (f as isize + off) as usize;
    let name = &b[start..start + nlen.saturating_sub(1)];
    f += 8;
    let mut kind = KIND_OTHER;
    if common & libc::ATTR_CMN_OBJTYPE != 0 {
        kind = match rd32(b, f) {
            1 => KIND_FILE,
            2 => KIND_DIR,
            5 => KIND_LINK,
            _ => KIND_OTHER,
        };
        f += 4;
    }
    let time = |f: usize| (rd64(b, f) as i64, rd64(b, f + 8) as i64);
    let secs = |t: (i64, i64)| t.0.clamp(0, u32::MAX as i64) as u32;
    let (mut modified, mut changed) = ((0, 0), (0, 0));
    if common & libc::ATTR_CMN_MODTIME != 0 {
        modified = time(f);
        f += 16;
    }
    let mtime = secs(modified);
    if common & libc::ATTR_CMN_CHGTIME != 0 {
        changed = time(f);
        f += 16;
    }
    let mut flags = 0;
    if common & libc::ATTR_CMN_FLAGS != 0 {
        flags = rd32(b, f);
        if flags & libc::UF_HIDDEN != 0 {
            kind |= FLAG_HIDDEN;
        }
        f += 4;
    }
    let mut inode = None;
    if common & libc::ATTR_CMN_FILEID != 0 {
        inode = Some(rd64(b, f));
        f += 8;
    }
    let mut came = false;
    if common & libc::ATTR_CMN_ADDEDTIME != 0 {
        // Moved, it's added and changed at once, 3 to 15 us apart. (Copied
        // or unpacked: 100 us at the least, what's in it coming between.)
        let added = time(f);
        came = (0..50_000).contains(&((changed.0 - added.0).saturating_mul(1_000_000_000).saturating_add(changed.1 - added.1)));
        f += 16;
    }
    if dirattr & libc::ATTR_DIR_ENTRYCOUNT != 0 {
        if rd32(b, f) == 0 && flags & SF_FIRMLINK == 0 {
            kind |= MAYBE_EMPTY;
        }
        f += 4;
    }
    if dirattr & libc::ATTR_DIR_MOUNTSTATUS != 0 {
        if rd32(b, f) & (libc::DIR_MNTSTATUS_MNTPOINT | DIR_MNTSTATUS_TRIGGER) != 0 {
            kind |= FLAG_MOUNT;
        }
        f += 4;
    }
    let mut links = 1u32;
    if fileattr & libc::ATTR_FILE_LINKCOUNT != 0 {
        links = rd32(b, f);
        f += 4;
    }
    let mut size = 0u64;
    if fileattr & libc::ATTR_FILE_DATALENGTH != 0 {
        size = rd64(b, f);
    }
    // (Finder2) A file with more than one name (hard links: Rust's builds
    // and pnpm's packages are full of them) is one file on the disk: each
    // name has its share, so a folder holding them all adds up to it once.
    if links > 1 && kind & 3 == KIND_FILE {
        size /= links as u64;
    }
    if name.is_empty() || name.len() > u16::MAX as usize {
        return;
    }
    // (Not a mounted volume's: it isn't in the index.)
    if let (Some(folders), Some(inode)) = (folders, inode)
        && kind & 3 == KIND_DIR
        && kind & FLAG_MOUNT == 0
    {
        let changed = if changed > modified { secs(changed) } else { 0 };
        folders.all.push(Within { at: l.ents.len() as u32, inode, changed, came });
    }
    l.ents.push(RawEnt { name_off: l.names.len() as u32, name_len: name.len() as u16, kind, size, mtime, child: NONE });
    l.names.extend_from_slice(name);
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;

    use super::{KIND_FILE, scan};

    /// A file with three names counts once among them, a third each.
    #[test]
    fn hard_links_share_their_size() {
        let dir = std::env::temp_dir().join(format!("fsearch-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("deps")).unwrap();
        std::fs::write(dir.join("deps/a"), vec![0u8; 9000]).unwrap();
        std::fs::hard_link(dir.join("deps/a"), dir.join("b")).unwrap();
        std::fs::hard_link(dir.join("deps/a"), dir.join("deps/c")).unwrap();
        std::fs::write(dir.join("d"), vec![0u8; 100]).unwrap();
        // (The walk refuses a link anywhere in a path: /var is one.)
        let real = dir.canonicalize().unwrap();
        let files: Vec<(Vec<u8>, u64)> = scan(real.as_os_str().as_bytes(), 2)
            .iter()
            .flat_map(|l| l.ents.iter().filter(|e| e.kind & 3 == KIND_FILE).map(|e| (l.names[e.name_off as usize..][..e.name_len as usize].to_vec(), e.size)))
            .collect();
        assert_eq!(files.iter().map(|f| f.1).sum::<u64>(), 9100, "{files:?}");
        assert!(files.iter().filter(|f| f.0 != b"d").all(|f| f.1 == 3000), "{files:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
