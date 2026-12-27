//! The index as it is right now: the immutable base, a bitset of base
//! entries that are gone, and a small overlay of entries added since.
//!
//! Every FSEvents directory event is handled the same way: list that one
//! directory and diff it against what we have. The diff is idempotent, so
//! replaying history, duplicate events, and events that race a compaction
//! are all harmless.

use crate::index::{Fx, Index, Laid, enc_size};
use crate::walk::{self, FLAG_MOUNT, KIND_DIR, Listing, NONE, RawEnt, Within};
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

#[derive(Clone, Copy)]
pub struct OEnt {
    pub kind: u8,
    pub size: u64,
    pub mtime: u32,
    /// `index::name_mask` of the entry's name, so a search rejects most of
    /// the overlay with one AND.
    pub mask: u64,
    /// Location prior of the nearest folder the base knows (set on insert).
    pub prior: i8,
    /// Its slot in `Live::flat` (set on insert).
    slot: u32,
}

impl OEnt {
    /// `path` may be the whole path or just the name.
    pub fn new(path: &[u8], kind: u8, size: u64, mtime: u32) -> OEnt {
        let name = &path[path.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1)..];
        OEnt { kind, size, mtime, mask: crate::index::name_mask(name), prior: 0, slot: 0 }
    }
}

/// The overlay laid out for searches: every entry's name mask in one array
/// to scan (walking the map cost ~7 ns an entry, 0.35 ms a search at 50k
/// entries), its path and value in the same slot. A removed entry's slot
/// is reused; until then its mask is 0, which no name has.
#[derive(Default)]
pub struct Flat {
    pub masks: Vec<u64>,
    pub items: Vec<(Vec<u8>, OEnt)>,
    free: Vec<u32>,
}

impl Flat {
    fn set(&mut self, path: &[u8], e: OEnt) {
        let s = e.slot as usize;
        if s == self.masks.len() {
            self.masks.push(0);
            self.items.push((Vec::new(), e));
        }
        self.masks[s] = e.mask;
        if self.items[s].0 != path {
            self.items[s].0 = path.to_vec();
        }
        self.items[s].1 = e;
    }

    fn clear(&mut self, e: OEnt) {
        self.masks[e.slot as usize] = 0;
        self.items[e.slot as usize].0 = Vec::new();
        self.free.push(e.slot);
    }
}

/// (Finder2) The folders in each folder listed lately, by their inodes: one
/// swapped for another of the same name (a build moved into the last one's
/// place) is told from it by that alone, as FSEvents says only that
/// something changed in the folder they're in. Listed after each rename,
/// the name's gone in between; listed once after both, it never was. For a
/// folder that isn't here, when its folders were renamed or moved to it
/// tells most of it (`Within::changed`: not for one written to right after);
/// so it's listed as soon as something changes in it, and one that is here
/// can wait (see `engine::BATCH`).
#[derive(Default)]
pub struct Seen {
    /// Each folder's: when, by `tick`, and (its folder's name, hashed; inode)
    /// in order.
    dirs: BTreeMap<Vec<u8>, (u32, Box<[(u64, u64)]>)>,
    tick: u32,
    inodes: usize,
}

/// How many folders are kept, and how many inodes for them all (2 MB): past
/// either, the older half goes.
const SEEN_DIRS: usize = 4096;
const SEEN_INODES: usize = 1 << 17;

impl Seen {
    pub fn has(&self, dir: &[u8]) -> bool {
        self.dirs.contains_key(dir)
    }

    fn put(&mut self, dir: &[u8], mut inodes: Vec<(u64, u64)>) {
        self.forget(dir);
        // (One with thousands of folders in it: listed as things change.)
        if inodes.len() > SEEN_INODES / 8 {
            return;
        }
        inodes.sort_unstable();
        self.tick += 1;
        self.inodes += inodes.len();
        self.dirs.insert(dir.to_vec(), (self.tick, inodes.into()));
        if self.dirs.len() > SEEN_DIRS || self.inodes > SEEN_INODES {
            let mut ticks: Vec<u32> = self.dirs.values().map(|(t, _)| *t).collect();
            let half = ticks.len() / 2;
            let from = *ticks.select_nth_unstable(half).1;
            self.dirs.retain(|_, (t, _)| *t >= from);
            self.inodes = self.dirs.values().map(|(_, i)| i.len()).sum();
        }
    }

    fn forget(&mut self, dir: &[u8]) {
        if let Some((_, gone)) = self.dirs.remove(dir) {
            self.inodes -= gone.len();
        }
    }

    /// `dir` is gone, or another's in its place: what was in it is too.
    fn forget_subtree(&mut self, dir: &[u8]) {
        self.forget(dir);
        let (lo, hi) = subtree_bounds(dir);
        while let Some(below) = self.dirs.range(lo.clone()..hi.clone()).next().map(|(k, _)| k.clone()) {
            self.forget(&below);
        }
    }
}

fn name_hash(name: &[u8]) -> u64 {
    use std::hash::BuildHasher;
    Fx.hash_one(name)
}

pub struct Live {
    pub base: Index,
    dead: Vec<u64>,
    pub dead_count: usize,
    pub over: BTreeMap<Vec<u8>, OEnt>,
    /// `over` laid out for searches.
    pub flat: Flat,
    /// Last FSEvents id fully applied.
    pub event_id: u64,
    /// Paths of directories added or removed since last drained; the
    /// content index re-syncs these whole subtrees.
    pub trees: Vec<Vec<u8>>,
    /// The last name search's scored names, reused while you type.
    pub names_cache: crate::query::NameCache,
    /// Wall-clock second up to which every change is known applied.
    pub synced_at: u32,
    /// Overlay folder -> prior of its nearest base folder.
    priors: HashMap<Vec<u8>, i8>,
    pub seen: Seen,
}

/// What `Live::fetch` read from disk for one folder update.
pub struct Fetched {
    path: Vec<u8>,
    recursive: bool,
    blocked: bool,
    attrs: Option<OEnt>,
    listing: Option<Listing>,
    /// How the listing differs from the index.
    changes: Vec<Change>,
    /// Its folders' inodes, for `Seen`.
    inodes: Vec<(u64, u64)>,
    scans: HashMap<Vec<u8>, Vec<Listing>>,
}

/// (Finder2) One way a folder differs from what the index holds for it:
/// `u32` is an entry of its listing, `Option<u32>` what's held, a base
/// entry or (None) one in the overlay.
#[derive(Debug, PartialEq)]
enum Change {
    New(u32),
    /// Something else has its name now: of another kind (a file where a
    /// folder was, say), or another folder.
    Other(u32, Option<u32>),
    /// Its size or date.
    Attrs(u32, Option<u32>),
    Gone(Vec<u8>, Option<u32>),
}

pub enum Applied {
    Done,
    /// The whole disk needs rescanning (history lost at the root).
    Rebuild,
}

impl Live {
    pub fn new(base: Index) -> Live {
        base.prefault();
        Live::lazy(base)
    }

    /// `new` without faulting the index in first: a restart's first search
    /// runs on it as mapped, and `Index::prefault` follows.
    pub fn lazy(base: Index) -> Live {
        let words = base.n.div_ceil(64);
        let event_id = base.event_id;
        let synced_at = base.synced_at;
        Live {
            base,
            dead: vec![0; words],
            dead_count: 0,
            over: BTreeMap::new(),
            flat: Flat::default(),
            event_id,
            trees: Vec::new(),
            names_cache: Default::default(),
            synced_at,
            priors: HashMap::new(),
            seen: Seen::default(),
        }
    }

    /// Put an entry in the overlay, stamping the prior it ranks with.
    fn put(&mut self, path: Vec<u8>, mut e: OEnt) {
        let cut = path.iter().rposition(|&b| b == b'/').unwrap_or(0);
        e.prior = match self.priors.get(&path[..cut]) {
            Some(&p) => p,
            None => {
                let mut up = &path[..cut];
                let mut prior = 0;
                while !up.is_empty() {
                    if let Some(d) = self.base.lookup(up).and_then(|e| self.base.dir_of(e)) {
                        prior = self.base.dir_prior()[d as usize];
                        break;
                    }
                    up = &up[..up.iter().rposition(|&b| b == b'/').unwrap_or(0)];
                }
                self.priors.insert(path[..cut].to_vec(), prior);
                prior
            }
        };
        e.slot = match self.over.get(&path) {
            Some(old) => old.slot,
            None => self.flat.free.pop().unwrap_or(self.flat.masks.len() as u32),
        };
        self.flat.set(&path, e);
        self.over.insert(path, e);
    }

    #[inline]
    pub fn is_dead(&self, i: u32) -> bool {
        self.dead[i as usize >> 6] & (1 << (i & 63)) != 0
    }

    fn kill(&mut self, i: u32) {
        let w = &mut self.dead[i as usize >> 6];
        if *w & (1 << (i & 63)) == 0 {
            *w |= 1 << (i & 63);
            self.dead_count += 1;
        }
    }

    fn kill_subtree(&mut self, e: u32) {
        self.kill(e);
        if let Some(d) = self.base.dir_of(e) {
            let (a, b) = (self.base.dir_start(d as usize), self.base.dir_end(d as usize));
            for i in a..b {
                self.kill(i);
            }
        }
    }

    fn drop_over_subtree(&mut self, path: &[u8]) {
        self.priors.remove(path);
        self.seen.forget_subtree(path);
        if let Some(o) = self.over.remove(path) {
            self.flat.clear(o);
        }
        let (lo, hi) = subtree_bounds(path);
        let keys: Vec<Vec<u8>> = self.over.range(lo..hi).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.priors.remove(&k);
            if let Some(o) = self.over.remove(&k) {
                self.flat.clear(o);
            }
        }
    }

    /// Alive base entry for a path, if the base has one.
    fn base_alive(&self, path: &[u8]) -> Option<u32> {
        self.base.lookup(path).filter(|&e| !self.is_dead(e))
    }

    fn remove_path(&mut self, path: &[u8]) {
        self.trees.push(path.to_vec());
        if let Some(e) = self.base_alive(path) {
            self.kill_subtree(e);
        }
        self.drop_over_subtree(path);
    }

    /// Bring one directory (or, with `recursive`, its whole subtree) in line
    /// with the disk.
    pub fn apply_dir(&mut self, path: &[u8], recursive: bool) -> Applied {
        let f = self.fetch(path, recursive);
        self.apply(f)
    }

    /// The disk half of `apply_dir`: list the folder (or stat it) and scan
    /// any folder that will be new to the index. Needs only `&self`, so the
    /// caller does this under a read lock and searches keep answering.
    pub fn fetch(&self, path: &[u8], recursive: bool) -> Fetched {
        let p = normalize(path);
        let mut f = Fetched { path: p, recursive, blocked: false, attrs: None, listing: None, changes: Vec::new(), inodes: Vec::new(), scans: HashMap::new() };
        // Not even an lstat inside folders we may not touch.
        if walk::blocked(&f.path) {
            f.blocked = true;
            return f;
        }
        if recursive {
            if f.path != b"/" {
                f.attrs = lstat(&f.path);
                // Flagged as a scan would, so the mounted volume isn't crawled.
                if let Some(a) = f.attrs.as_mut().filter(|a| a.kind & 3 == KIND_DIR && walk::is_mount(&f.path)) {
                    a.kind |= FLAG_MOUNT;
                }
                if f.attrs.is_some_and(|a| a.kind & 3 == KIND_DIR && a.kind & FLAG_MOUNT == 0) {
                    f.scans.insert(f.path.clone(), walk::scan(&f.path, 4));
                }
            }
            return f;
        }
        let known = self.seen.dirs.get(&f.path).is_some_and(|(_, inodes)| !inodes.is_empty());
        let Some((listing, folders)) = walk::list_folders(&f.path, !known) else {
            f.attrs = lstat(&f.path);
            return f;
        };
        f.changes = self.diff(&f.path, &listing, &folders);
        f.inodes = folders.iter().map(|w| (name_hash(name_in(&listing, w.at)), w.inode)).collect();
        // Children that will be added as folders get their subtree scanned now.
        for c in &f.changes {
            let (Change::New(i) | Change::Other(i, _)) = *c else { continue };
            let r = &listing.ents[i as usize];
            if r.kind & 3 == KIND_DIR && r.kind & FLAG_MOUNT == 0 {
                let child = join(&f.path, name_in(&listing, i));
                let ls = walk::scan(&child, 4);
                f.scans.insert(child, ls);
            }
        }
        f.listing = Some(listing);
        f
    }

    /// (Finder2) How `p`, as just listed, differs from what the index holds
    /// for it. Both in name order (the base keeps its folders so), side by
    /// side: nothing is copied or hashed for a child that's as it was.
    fn diff(&self, p: &[u8], l: &Listing, folders: &[Within]) -> Vec<Change> {
        let mut order: Vec<u32> = (0..l.ents.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| name_in(l, a).cmp(name_in(l, b)));
        // (A folder written to while it's listed can list a name twice.)
        order.dedup_by(|a, b| name_in(l, *a) == name_in(l, *b));
        let mut listed = order.iter().copied().peekable();
        let seen = self.seen.dirs.get(p).map_or(&[][..], |(_, seen)| seen);
        // (All before that is in the index, but for how events trail.)
        let since = self.synced_at.saturating_sub(crate::engine::SYNC_MARGIN);
        // None: maybe. Not listed lately, but renamed since the index was as
        // of, or its access changed, say, or it was unpacked.
        let swapped = |i: u32, name: &[u8]| {
            let Ok(at) = folders.binary_search_by_key(&i, |w| w.at) else { return Some(false) };
            let now = &folders[at];
            match seen.binary_search_by_key(&name_hash(name), |s| s.0) {
                Ok(was) => Some(seen[was].1 != now.inode),
                Err(_) if now.changed == 0 || now.changed < since => Some(false),
                Err(_) => now.came.then_some(true),
            }
        };
        let (mut out, mut maybe) = (Vec::new(), Vec::new());
        let mut held = |name: &[u8], kind: u8, base: Option<u32>, changed: &dyn Fn(&RawEnt) -> bool| {
            while let Some(i) = listed.next_if(|&i| name_in(l, i) < name) {
                out.push(Change::New(i));
            }
            let Some(i) = listed.next_if(|&i| name_in(l, i) == name) else {
                return out.push(Change::Gone(name.to_vec(), base));
            };
            let r = &l.ents[i as usize];
            let swap = if r.kind & 3 == KIND_DIR { swapped(i, name) } else { Some(false) };
            if swap.is_none() {
                maybe.push((i, base));
            }
            if r.kind & 3 != kind & 3 || swap == Some(true) {
                out.push(Change::Other(i, base));
            } else if changed(r) {
                out.push(Change::Attrs(i, base));
            }
        };
        let (over, below) = self.over_children(p);
        let mut over = over.into_iter().peekable();
        let differs = |o: &OEnt, r: &RawEnt| (o.kind, o.size, o.mtime) != (r.kind, r.size, r.mtime);
        if let Some(d) = self.base_alive(p).and_then(|e| self.base.dir_of(e)) {
            for c in self.base.children(d).filter(|&c| !self.is_dead(c as u32)) {
                let name = self.base.name(c);
                while let Some((n, o)) = over.next_if(|o| *o.0 < *name) {
                    held(n, o.kind, None, &|r| differs(o, r));
                }
                // (Held in both: the overlay's is the later one.)
                if over.peek().is_some_and(|o| *o.0 == *name) {
                    continue;
                }
                held(&name, self.base.kind(c), Some(c as u32), &|r| {
                    r.kind & 3 != KIND_DIR && (self.base.size_raw(c) != enc_size(r.size) || self.base.mtime(c) != r.mtime)
                });
            }
        }
        for (n, o) in over {
            held(n, o.kind, None, &|r| differs(o, r));
        }
        out.extend(listed.map(Change::New));
        // A folder that's gone and isn't held, but what was in it is: it was
        // listed for an event of its own, and renamed before this one was.
        for name in below {
            if self.base_alive(&join(p, name)).is_none() && order.binary_search_by(|&i| name_in(l, i).cmp(name)).is_err() {
                out.push(Change::Gone(name.to_vec(), None));
            }
        }
        // (It was, if a folder's name came or went beside it: that's where
        // the one before it went, or what this one was called.)
        let folder = |c: &Change| match c {
            Change::New(i) => l.ents[*i as usize].kind & 3 == KIND_DIR,
            Change::Gone(name, was) => self.kind_held(&join(p, name), *was) & 3 == KIND_DIR,
            _ => false,
        };
        if !maybe.is_empty() && out.iter().any(folder) {
            out.extend(maybe.into_iter().map(|(i, was)| Change::Other(i, was)));
        }
        out
    }

    /// What the overlay holds right in `p`, in name order; and the folders in
    /// `p` it only holds something below. What's in its folders is stepped
    /// over, not walked: the home folder's changes often, and most of the
    /// overlay is somewhere below it.
    fn over_children(&self, p: &[u8]) -> (Vec<(&[u8], &OEnt)>, Vec<&[u8]>) {
        let (mut lo, hi) = subtree_bounds(p);
        let plen = lo.len();
        let (mut out, mut below): (Vec<(&[u8], &OEnt)>, Vec<&[u8]>) = Default::default();
        'seek: loop {
            for (k, o) in self.over.range::<[u8], _>((Bound::Included(&lo[..]), Bound::Excluded(&hi[..]))) {
                let Some(slash) = k[plen..].iter().position(|&b| b == b'/') else {
                    out.push((&k[plen..], o));
                    continue;
                };
                let name = &k[plen..plen + slash];
                if out.binary_search_by(|(n, _)| (*n).cmp(name)).is_err() {
                    below.push(name);
                }
                lo = subtree_bounds(&k[..plen + slash]).1;
                continue 'seek;
            }
            return (out, below);
        }
    }

    /// The memory half of `apply_dir`: diff what `fetch` read into the index.
    pub fn apply(&mut self, mut f: Fetched) -> Applied {
        if f.blocked {
            return Applied::Done;
        }
        let p = std::mem::take(&mut f.path);
        if f.recursive {
            if p == b"/" {
                return Applied::Rebuild;
            }
            self.remove_path(&p);
            if let Some(attrs) = f.attrs {
                let scan = f.scans.remove(&p);
                self.add_new(p, attrs, scan);
            }
            return Applied::Done;
        }
        let Some(listing) = f.listing else {
            if f.attrs.is_none() {
                self.remove_path(&p);
            } else if !self.seen.has(&p) {
                // (One that can't be read, as Spotlight's own can't without
                // Full Disk Access, changing 6 times a second: it's been
                // looked at, for all that can be seen in it.)
                self.seen.put(&p, Vec::new());
            }
            return Applied::Done;
        };
        // (Finder2) As `fetch` found it. Another applied since may have added
        // or removed this folder, or one holding it: each change is as good
        // made twice, and what the disk did between the two listings has an
        // event of its own coming.
        self.seen.put(&p, f.inodes);
        for change in f.changes {
            match change {
                Change::New(i) => {
                    let (child, now) = found(&p, &listing, i);
                    let scan = f.scans.remove(&child);
                    self.add_new(child, now, scan);
                }
                Change::Other(i, was) => {
                    let (child, now) = found(&p, &listing, i);
                    self.remove_child(&child, was);
                    let scan = f.scans.remove(&child);
                    self.add_new(child, now, scan);
                }
                Change::Attrs(i, was) => {
                    if let Some(c) = was {
                        self.kill(c);
                    }
                    let (child, now) = found(&p, &listing, i);
                    self.put(child, now);
                }
                Change::Gone(name, was) => self.remove_child(&join(&p, &name), was),
            }
        }
        Applied::Done
    }

    /// What `child` is held as: the base entry `was`, or (None) in the
    /// overlay; or only what's below it is held.
    fn kind_held(&self, child: &[u8], was: Option<u32>) -> u8 {
        was.map_or_else(|| self.over.get(child).map_or(KIND_DIR, |o| o.kind), |c| self.base.kind(c as usize))
    }

    /// `child`, held as the base entry `was` (or None: in the overlay), is
    /// gone: and with a folder, what was added in it.
    fn remove_child(&mut self, child: &[u8], was: Option<u32>) {
        let folder = self.kind_held(child, was) & 3 == KIND_DIR;
        if folder {
            self.trees.push(child.to_vec());
        }
        if folder || was.is_none() {
            self.drop_over_subtree(child);
        }
        if let Some(c) = was {
            self.kill_subtree(c);
        }
    }

    /// Add an entry and, if it is a directory, its subtree (`scan`, read
    /// ahead by `fetch`; scanned here if missing).
    fn add_new(&mut self, path: Vec<u8>, e: OEnt, scan: Option<Vec<Listing>>) {
        let is_dir = e.kind & 3 == KIND_DIR && e.kind & FLAG_MOUNT == 0;
        // (Another applied since may have added a folder by its name, which
        // it was a moment ago.)
        self.drop_over_subtree(&path);
        self.put(path.clone(), e);
        if !is_dir {
            return;
        }
        self.trees.push(path.clone());
        let ls = scan.unwrap_or_else(|| walk::scan(&path, 4));
        for_each_path(&ls, &path, |p, r| {
            let e = OEnt::new(&p, r.kind, r.size, r.mtime);
            self.put(p, e);
        });
    }

    /// Folders whose listing may have changed since `since` (a wall-clock
    /// second): adding, removing or renaming an entry bumps its folder's
    /// mtime. One lstat per folder, in parallel, under a read lock;
    /// relisting the few that changed is `apply_dir`'s job. This is how lost
    /// FSEvents history is recovered without crawling the whole disk.
    pub fn changed_dirs(&self, since: u32) -> Vec<Vec<u8>> {
        use rayon::prelude::*;
        let idx = &self.base;
        let de = idx.dir_entries();
        let check = |p: &[u8]| !walk::blocked(p) && lstat(p).is_some_and(|o| o.mtime >= since);
        let pool = stat_pool();
        let mut out: Vec<Vec<u8>> = pool.install(|| {
            (1..idx.d)
                .into_par_iter()
                .with_min_len(1024)
                .filter(|&k| !self.is_dead(de.get(k)))
                .map_init(Vec::new, |buf, k| {
                    idx.path(de.get(k) as usize, buf);
                    check(buf).then(|| buf.clone())
                })
                .flatten()
                .collect()
        });
        out.extend(self.over.iter().filter(|(p, o)| o.kind & 3 == KIND_DIR && o.kind & FLAG_MOUNT == 0 && check(p)).map(|(p, _)| p.clone()));
        if lstat(b"/").is_some_and(|o| o.mtime >= since) {
            out.push(b"/".to_vec());
        }
        out.sort();
        out
    }

    /// (Finder2) Everything alive, laid out for a new index to be written
    /// from. As `Index::build` lays out `to_listings`, to the byte, without
    /// a copy of the whole index in listings first: the base has it nearly
    /// so already. What's in the overlay is put in its place, by name.
    pub(crate) fn lay_out<'a>(&'a self) -> Laid {
        let base = &self.base;
        // The overlay's names, and which of them the base has.
        let name_at = |k: &[u8]| k.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let mut over: HashMap<&'a [u8], (u32, u32), Fx> = HashMap::with_hasher(Fx);
        for k in self.over.keys() {
            over.insert(&k[name_at(k)..], (NONE, NONE));
        }
        if !over.is_empty() {
            for k in 0..base.u as u32 {
                if let Some(o) = over.get_mut(&*base.uname(k)) {
                    o.0 = k;
                }
            }
        }
        let mut names = Names { base, ids: vec![NONE; base.u], over, text: Vec::new(), off: vec![0] };
        // The overlay's entries by the folder they're in: one of the base's
        // (by dir id), or one of its own (by path). In name order, as the
        // overlay is.
        let mut in_base: HashMap<u32, Vec<(&'a [u8], &OEnt)>, Fx> = HashMap::with_hasher(Fx);
        let mut in_over: HashMap<&'a [u8], Vec<(&'a [u8], &OEnt)>, Fx> = HashMap::with_hasher(Fx);
        let mut buf = Vec::new();
        let mut last: Option<(&[u8], Option<u32>)> = None;
        for (k, o) in &self.over {
            let cut = name_at(k).saturating_sub(1);
            let parent: &[u8] = if cut == 0 { b"/" } else { &k[..cut] };
            // (Most follow one from the same folder.)
            let d = match last {
                Some((p, d)) if p == parent => d,
                _ => self.base_alive(parent).and_then(|e| {
                    // (`lookup` takes "/A" for "/a", if there's no "/A".)
                    base.path(e as usize, &mut buf);
                    if buf == parent { base.dir_of(e) } else { None }
                }),
            };
            last = Some((parent, d));
            match d {
                Some(d) => in_base.entry(d).or_default().push((k, o)),
                None => in_over.entry(parent).or_default().push((k, o)),
            }
        }

        let mut l = Laid::with_capacity(base.n - self.dead_count + self.over.len(), base.d);
        let root = names.base(base.ent_name(0));
        l.push(root, KIND_DIR, 0, 0, 0);
        // Folders whose children come next: their entry, and where from.
        let mut stack = vec![(0u32, Folder::Base(0))];
        let mut kids = Vec::new();
        while let Some((e, folder)) = stack.pop() {
            let start = l.kind.len();
            let added = match folder {
                Folder::Base(d) => in_base.get(&d),
                Folder::Over(path) => in_over.get(path),
            };
            let mut added = added.map_or(&[][..], |v| v).iter().peekable();
            let add = |l: &mut Laid, names: &mut Names, kids: &mut Vec<_>, &(k, o): &(&'a [u8], &OEnt)| {
                let at = l.push(names.over(&k[name_at(k)..]), o.kind, e, enc_size(o.size), o.mtime);
                if o.kind & 3 == KIND_DIR && o.kind & FLAG_MOUNT == 0 {
                    kids.push((at, Folder::Over(k)));
                }
            };
            if let Folder::Base(d) = folder {
                let children = base.children(d);
                // Its folders' ids follow one another, in entry order.
                let mut next = base.dirs_before(children.start as u32);
                for c in children {
                    let dir = (next < base.d && base.dir_entry(next) as usize == c).then_some(next as u32);
                    next += dir.is_some() as usize;
                    if self.is_dead(c as u32) {
                        continue;
                    }
                    if added.peek().is_some() {
                        let name = base.name(c);
                        while let Some(o) = added.next_if(|(k, _)| k[name_at(k)..] < *name) {
                            add(&mut l, &mut names, &mut kids, o);
                        }
                    }
                    let at = l.push(names.base(base.ent_name(c)), base.kind(c), e, base.size_raw(c), base.mtime(c));
                    kids.extend(dir.map(|d| (at, Folder::Base(d))));
                }
            }
            added.for_each(|o| add(&mut l, &mut names, &mut kids, o));
            l.blocks.push((e, start as u32, (l.kind.len() - start) as u32));
            stack.extend(kids.drain(..).rev());
        }
        (l.unames, l.uoff) = (names.text, names.off);
        l
    }

    /// Everything alive, as listings for Index::build.
    pub fn to_listings(&self) -> Vec<Listing> {
        let mut by_parent: HashMap<&[u8], Vec<(&[u8], OEnt)>> = HashMap::new();
        for (k, v) in &self.over {
            let cut = k.iter().rposition(|&b| b == b'/').unwrap_or(0);
            let parent: &[u8] = if cut == 0 { b"/" } else { &k[..cut] };
            by_parent.entry(parent).or_default().push((&k[cut + 1..], *v));
        }
        let mut out = Vec::new();
        // (base dir id if alive in base, path, listing id)
        let mut stack: Vec<(Option<u32>, Vec<u8>, u32)> = vec![(Some(0), b"/".to_vec(), 0)];
        let mut next = 1u32;
        while let Some((bd, path, id)) = stack.pop() {
            let mut l = Listing { id, names: Vec::new(), ents: Vec::new() };
            let mut push = |l: &mut Listing, name: &[u8], kind: u8, size: u64, mtime: u32, child_path: Option<Vec<u8>>, bdir: Option<u32>| {
                let child = match child_path {
                    Some(cp) => {
                        let c = next;
                        next += 1;
                        stack.push((bdir, cp, c));
                        c
                    }
                    None => NONE,
                };
                l.ents.push(RawEnt { name_off: l.names.len() as u32, name_len: name.len() as u16, kind, size, mtime, child });
                l.names.extend_from_slice(name);
            };
            if let Some(d) = bd {
                for c in self.base.children(d) {
                    if self.is_dead(c as u32) {
                        continue;
                    }
                    let name = self.base.name(c);
                    let k = self.base.kind(c);
                    let sub = self.base.dir_of(c as u32);
                    let cp = sub.map(|_| join(&path, &name));
                    push(&mut l, &name, k, self.base.size_of(c), self.base.mtime(c), cp, sub);
                }
            }
            if let Some(kids) = by_parent.get(path.as_slice()) {
                for &(name, o) in kids {
                    let descend = o.kind & 3 == KIND_DIR && o.kind & FLAG_MOUNT == 0;
                    push(&mut l, name, o.kind, o.size, o.mtime, descend.then(|| join(&path, name)), None);
                }
            }
            out.push(l);
        }
        out
    }
}

/// A folder being laid out: one of the base's, or one in the overlay.
enum Folder<'a> {
    Base(u32),
    Over(&'a [u8]),
}

/// Names for a `Laid`, each given an id the first time it's asked for.
struct Names<'a> {
    base: &'a Index,
    /// Per name of the base: its id, or NONE so far.
    ids: Vec<u32>,
    /// The overlay's names: the base's id for one it has too, else NONE;
    /// and the id given to one it hasn't.
    over: HashMap<&'a [u8], (u32, u32), Fx>,
    text: Vec<u8>,
    off: Vec<u32>,
}

impl<'a> Names<'a> {
    fn add(text: &mut Vec<u8>, off: &mut Vec<u32>, name: &[u8]) -> u32 {
        text.extend_from_slice(name);
        off.push(text.len() as u32);
        off.len() as u32 - 2
    }

    /// The base's name `k`.
    fn base(&mut self, k: u32) -> u32 {
        let id = &mut self.ids[k as usize];
        if *id == NONE {
            *id = Names::add(&mut self.text, &mut self.off, &self.base.uname(k));
        }
        *id
    }

    /// One of the overlay's.
    fn over(&mut self, name: &[u8]) -> u32 {
        let (base, id) = self.over.get_mut(name).expect("one of the overlay's");
        if *base != NONE {
            let k = *base;
            return self.base(k);
        }
        if *id == NONE {
            *id = Names::add(&mut self.text, &mut self.off, name);
        }
        *id
    }
}

/// The name of a listing's entry `i`.
fn name_in(l: &Listing, i: u32) -> &[u8] {
    let r = &l.ents[i as usize];
    &l.names[r.name_off as usize..][..r.name_len as usize]
}

/// The path and value of `i`, listed in `p`.
fn found(p: &[u8], l: &Listing, i: u32) -> (Vec<u8>, OEnt) {
    let (r, name) = (&l.ents[i as usize], name_in(l, i));
    (join(p, name), OEnt::new(name, r.kind, r.size, r.mtime))
}

/// Threads for bulk lstat: path lookups scale further than opens do.
pub fn stat_pool() -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new().num_threads(12).start_handler(|_| crate::no_materialize()).build().unwrap()
}

/// Visit every entry of a scan with its full path.
pub fn for_each_path(ls: &[Listing], root: &[u8], mut f: impl FnMut(Vec<u8>, &RawEnt)) {
    let mut by_id: HashMap<u32, &Listing> = HashMap::with_capacity(ls.len());
    for l in ls {
        by_id.insert(l.id, l);
    }
    let mut stack = vec![(0u32, root.to_vec())];
    while let Some((id, path)) = stack.pop() {
        let Some(l) = by_id.get(&id) else { continue };
        for r in &l.ents {
            let p = join(&path, &l.names[r.name_off as usize..][..r.name_len as usize]);
            if r.child != NONE {
                stack.push((r.child, p.clone()));
            }
            f(p, r);
        }
    }
}

pub(crate) fn normalize(path: &[u8]) -> Vec<u8> {
    let mut p = path.to_vec();
    while p.len() > 1 && p.last() == Some(&b'/') {
        p.pop();
    }
    p
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
    p.extend_from_slice(dir);
    if dir != b"/" {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

/// Key range holding everything strictly under `path`.
fn subtree_bounds(path: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let lo = join(path, b"");
    let mut hi = lo.clone();
    *hi.last_mut().unwrap() += 1; // '/' + 1 == '0'
    (lo, hi)
}

pub fn lstat(path: &[u8]) -> Option<OEnt> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let kind = match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => walk::KIND_FILE,
        libc::S_IFDIR => KIND_DIR,
        libc::S_IFLNK => walk::KIND_LINK,
        _ => walk::KIND_OTHER,
    };
    Some(OEnt::new(path, kind, st.st_size as u64, st.st_mtime.clamp(0, u32::MAX as i64) as u32))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An index of `root` with real paths: the folders above it as one-entry
    /// listings, then a scan of it.
    pub(crate) fn base_for(root: &[u8]) -> Index {
        let comps: Vec<&[u8]> = root.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
        let k = comps.len() as u32;
        let above = |(i, c): (usize, &&[u8])| {
            let e = RawEnt { name_off: 0, name_len: c.len() as u16, kind: KIND_DIR, size: 0, mtime: 0, child: i as u32 + 1 };
            Listing { id: i as u32, names: c.to_vec(), ents: vec![e] }
        };
        let mut ls: Vec<Listing> = comps.iter().enumerate().map(above).collect();
        for mut l in walk::scan(root, 2) {
            l.id += k;
            for e in l.ents.iter_mut().filter(|e| e.child != NONE) {
                e.child += k;
            }
            ls.push(l);
        }
        Index::build(ls, 0, 0, b"")
    }

    /// A folder deleted (or made a file) while only its parent's event
    /// arrives: what was added inside it since the save goes too, and its
    /// content is resynced.
    #[test]
    fn folder_gone_takes_what_was_added() {
        let d = std::env::temp_dir().join(format!("fsearch-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["sub/old", "swap/old"] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "x").unwrap();
        }
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let mut live = Live::new(base_for(&root));
        for f in ["sub", "swap"] {
            std::fs::write(d.join(f).join("new"), "x").unwrap();
            live.apply_dir(&join(&root, f.as_bytes()), false);
        }
        std::fs::remove_dir_all(d.join("sub")).unwrap();
        std::fs::remove_dir_all(d.join("swap")).unwrap();
        std::fs::write(d.join("swap"), "x").unwrap();
        live.trees.clear();
        live.apply_dir(&root, false);
        let _ = std::fs::remove_dir_all(&d);
        let rel = |k: &Vec<u8>| String::from_utf8_lossy(&k[root.len()..]).into_owned();
        assert_eq!(live.over.keys().filter(|k| k.starts_with(&root)).map(rel).collect::<Vec<_>>(), ["/swap"]);
        live.trees.sort();
        assert_eq!(live.trees.iter().map(rel).collect::<Vec<_>>(), ["/sub", "/swap"]);
    }

    /// Everything alive under `root`: path (from it), kind, size, date.
    fn alive(live: &Live, root: &[u8]) -> BTreeMap<String, (u8, u64, u32)> {
        let mut out = BTreeMap::new();
        for_each_path(&live.to_listings(), b"/", |p, r| {
            if let Some(rel) = p.strip_prefix(root).filter(|rel| !rel.is_empty()) {
                // (A folder's own date isn't kept up: only what's in it is.)
                let folder = r.kind & 3 == KIND_DIR;
                let was = out.insert(String::from_utf8_lossy(rel).into_owned(), (r.kind & 3, if folder { 0 } else { r.size }, if folder { 0 } else { r.mtime }));
                assert!(was.is_none(), "{} is held twice", String::from_utf8_lossy(&p));
            }
        });
        out
    }

    /// Files and folders made, changed, removed, renamed and swapped for one
    /// another at random; the folders FSEvents would tell of listed and
    /// applied together, in any order: the index holds what's on the disk.
    #[test]
    fn follows_the_disk() {
        let d = std::env::temp_dir().join(format!("fsearch-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut roll = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        // (Names where a folder's own contents sort among its neighbours':
        // "a.b" < "a/b" < "a0", and ones apart by case would be the same.)
        let names = ["a", "a.b", "a0", "a b", "b", "ba", "c", "z-1", "é", "名"];
        let mut live = Live::new(base_for(&root));
        let mut swaps = 0;
        for round in 0..150 {
            let mut told = std::collections::BTreeSet::new();
            for _ in 0..=roll(12) {
                let mut at = d.clone();
                for _ in 0..roll(4) {
                    let next = at.join(names[roll(names.len())]);
                    if next.is_dir() {
                        at = next;
                    }
                }
                let (it, other) = (at.join(names[roll(names.len())]), d.join(names[roll(names.len())]));
                told.insert(at.clone());
                match roll(7) {
                    // Two folders in each other's place, all at once. (Where
                    // that can't be told, the engine doesn't wait: see `Seen`.)
                    6 if it.is_dir() && other.is_dir() && !other.starts_with(&it) && !it.starts_with(&other) => {
                        let known = |p: &std::path::Path| live.seen.has(p.as_os_str().as_encoded_bytes());
                        if known(&at) && known(&d) {
                            let aside = d.join("aside");
                            for (from, to) in [(&it, &aside), (&other, &it), (&aside, &other)] {
                                std::fs::rename(from, to).unwrap();
                            }
                            swaps += 1;
                            told.insert(d.clone());
                        }
                    }
                    0 | 1 if !it.is_dir() => std::fs::write(&it, "x".repeat(roll(5000))).unwrap(),
                    2 if !it.exists() => {
                        // A folder with folders: FSEvents tells of each.
                        std::fs::create_dir_all(it.join("in/deep")).unwrap();
                        std::fs::write(it.join("in/file"), "x").unwrap();
                        told.extend([it.clone(), it.join("in"), it.join("in/deep")]);
                    }
                    3 if it.is_dir() => std::fs::remove_dir_all(&it).unwrap(),
                    3 | 4 if it.is_file() => {
                        std::fs::remove_file(&it).unwrap();
                        if roll(2) == 0 {
                            std::fs::create_dir(&it).unwrap();
                        }
                    }
                    5 if it.exists() && !other.starts_with(&it) && !other.exists() => {
                        std::fs::rename(&it, &other).unwrap();
                        told.insert(d.clone());
                    }
                    _ => {}
                }
            }
            let mut told: Vec<Vec<u8>> = told.into_iter().map(|p| p.into_os_string().into_encoded_bytes()).collect();
            for i in (1..told.len()).rev() {
                told.swap(i, roll(i + 1));
            }
            let fetched: Vec<Fetched> = told.iter().map(|p| live.fetch(p, roll(20) == 0)).collect();
            for f in fetched {
                live.apply(f);
            }
            assert_eq!(alive(&live, &root), alive(&Live::new(base_for(&root)), &root), "round {round}");
            // Laid out as it is, the index is the one its listings make.
            let saved = d.with_extension("index");
            Index::save_laid(live.lay_out(), 7, 9, &root, &saved).unwrap();
            let built = d.with_extension("built");
            Index::build(live.to_listings(), 7, 9, &root).save(&built).unwrap();
            assert!(std::fs::read(&saved).unwrap() == std::fs::read(&built).unwrap(), "round {round}");
            // Now and then, folded into the base.
            if roll(15) == 0 {
                let seen = std::mem::take(&mut live.seen);
                live = Live::new(Index::load(&saved).unwrap());
                live.seen = seen;
            }
        }
        assert!(swaps >= 10, "{swaps}");
        let _ = std::fs::remove_dir_all(&d);
        for made in ["index", "built"] {
            let _ = std::fs::remove_file(d.with_extension(made));
        }
    }

    /// A folder swapped for another of the same name, the one they're in
    /// listed only after both renames: the index has what's in it now. (Listed
    /// before, so its inode's known: the engine sees to that.)
    #[test]
    fn swapped_for_another() {
        let d = std::env::temp_dir().join(format!("fsearch-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["dist/js/old", "next/js/new"] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "x").unwrap();
        }
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let mut live = Live::new(base_for(&root));
        assert!(!live.seen.has(&root));
        live.apply_dir(&root, false);
        assert!(live.seen.has(&root) && live.over.is_empty());
        for round in 0..3 {
            live.apply_dir(&join(&root, b"dist"), false);
            for (from, to) in [("dist", "dist.old"), ("next", "dist"), ("dist.old", "next")] {
                std::fs::rename(d.join(from), d.join(to)).unwrap();
            }
            live.trees.clear();
            live.apply_dir(&root, false);
            let (dist, next) = if round % 2 == 0 { ("new", "old") } else { ("old", "new") };
            let now = ["/dist".into(), "/dist/js".into(), format!("/dist/js/{dist}"), "/next".into(), "/next/js".into(), format!("/next/js/{next}")];
            assert_eq!(alive(&live, &root).into_keys().collect::<Vec<_>>(), now);
            // (Its files' contents are read again too.)
            assert!(live.trees.contains(&join(&root, b"dist")));
            // (Which folders the other one had says nothing of this one's.)
            assert!(!live.seen.has(&join(&root, b"dist")));
            // Nothing's done again for one that's as it was.
            live.trees.clear();
            live.apply_dir(&root, false);
            assert!(live.trees.is_empty());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The same, the folder they're in not listed since F2 started: told by
    /// when they were moved. Not again and again, nor of an old move.
    #[test]
    fn swapped_unseen() {
        let d = std::env::temp_dir().join(format!("fsearch-unseen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["dist/js/old", "next/js/new", "other/file"] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "x").unwrap();
        }
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let as_of = |secs: u32| {
            let mut live = Live::new(base_for(&root));
            live.synced_at = secs;
            live
        };
        let now = crate::query::now_secs();
        let (mut live, mut later) = (as_of(now), as_of(now + 1000));
        for (from, to) in [("dist", "dist.old"), ("next", "dist")] {
            std::fs::rename(d.join(from), d.join(to)).unwrap();
        }
        live.apply_dir(&root, false);
        let held = ["/dist", "/dist.old", "/dist.old/js", "/dist.old/js/old", "/dist/js", "/dist/js/new", "/other", "/other/file"];
        assert_eq!(alive(&live, &root).into_keys().collect::<Vec<_>>(), held);
        assert!(!live.trees.contains(&join(&root, b"other")));
        live.trees.clear();
        live.apply_dir(&root, false);
        assert!(live.trees.is_empty());
        later.apply_dir(&root, false);
        assert!(!later.trees.contains(&join(&root, b"dist")));
        // One moved in from elsewhere, in the other's place.
        let mut live = as_of(now);
        std::fs::create_dir_all(d.join("other/far/in")).unwrap();
        live.apply_dir(&join(&root, b"other"), false);
        std::fs::rename(d.join("dist"), d.join("other/away")).unwrap();
        std::fs::rename(d.join("other/far"), d.join("dist")).unwrap();
        live.apply_dir(&root, false);
        assert!(alive(&live, &root).contains_key("/dist/in") && !alive(&live, &root).contains_key("/dist/js"));
        // Only its access changed: nothing's read again.
        let mut live = as_of(now);
        std::fs::set_permissions(d.join("other"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        std::fs::write(d.join("file"), "x").unwrap();
        live.apply_dir(&root, false);
        assert!(live.over.contains_key(&join(&root, b"file")) && !live.trees.contains(&join(&root, b"other")));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Nothing's left of a folder that was something else a moment before,
    /// listed in between.
    #[test]
    fn nothing_left_behind() {
        let d = std::env::temp_dir().join(format!("fsearch-left-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let at = |name: &str| join(&root, name.as_bytes());
        let mut live = Live::new(base_for(&root));
        // Unpacked under another name first, as packages are: that one told
        // of, then renamed before the folder it's in is listed.
        std::fs::create_dir(d.join(".tmp")).unwrap();
        std::fs::write(d.join(".tmp/file"), "x").unwrap();
        live.apply_dir(&at(".tmp"), false);
        std::fs::rename(d.join(".tmp"), d.join("pkg")).unwrap();
        live.apply_dir(&root, false);
        assert_eq!(alive(&live, &root).into_keys().collect::<Vec<_>>(), ["/pkg", "/pkg/file"]);
        assert!(!live.over.keys().any(|k| k.starts_with(&at(".tmp"))));
        // A new folder and one in it, listed as the inner one becomes a file.
        std::fs::create_dir_all(d.join("s/x")).unwrap();
        std::fs::write(d.join("s/x/y"), "x").unwrap();
        let outer = live.fetch(&root, false);
        std::fs::remove_dir_all(d.join("s/x")).unwrap();
        std::fs::write(d.join("s/x"), "x").unwrap();
        let inner = live.fetch(&at("s"), false);
        live.apply(outer);
        live.apply(inner);
        assert_eq!(alive(&live, &root).into_keys().collect::<Vec<_>>(), ["/pkg", "/pkg/file", "/s", "/s/x"]);
        assert!(!live.over.contains_key(&at("s/x/y")));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A folder that can't be read has been looked at too (else each change
    /// in it has all that's waiting applied), and what's held in it stays.
    #[test]
    fn seen_though_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("fsearch-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("locked/in")).unwrap();
        let d = d.canonicalize().unwrap();
        let root = d.as_os_str().as_encoded_bytes().to_vec();
        let locked = join(&root, b"locked");
        let mode = |m| std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(m)).unwrap();
        let mut live = Live::new(base_for(&root));
        mode(0);
        live.apply_dir(&locked, false);
        assert!(live.seen.has(&locked) && live.over.is_empty() && live.dead_count == 0);
        // One that's gone hasn't.
        mode(0o755);
        std::fs::remove_dir_all(d.join("locked")).unwrap();
        live.apply_dir(&locked, false);
        assert!(!live.seen.has(&locked) && alive(&live, &root).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Folders seen are kept to a limit, the latest of them.
    #[test]
    fn seen_to_a_limit() {
        let mut seen = Seen::default();
        for i in 0..3 * SEEN_DIRS {
            seen.put(format!("/{i}").as_bytes(), vec![(1, 1); 40]);
        }
        assert!(seen.dirs.len() <= SEEN_DIRS && seen.inodes <= SEEN_INODES && seen.dirs.len() > SEEN_INODES / 40 / 3);
        assert_eq!(seen.inodes, 40 * seen.dirs.len());
        assert!(seen.has(format!("/{}", 3 * SEEN_DIRS - 1).as_bytes()) && !seen.has(b"/0"));
        seen.put(b"/a", Vec::new());
        seen.put(b"/a/b/c", vec![(1, 1)]);
        seen.put(b"/a.b", Vec::new());
        seen.forget_subtree(b"/a");
        assert!(!seen.has(b"/a") && !seen.has(b"/a/b/c") && seen.has(b"/a.b"));
        seen.put(b"/many", vec![(1, 1); SEEN_INODES]);
        assert!(!seen.has(b"/many") && seen.has(b"/a.b"));
    }

    /// What's right in a folder, in order, stepping over what's in its own.
    #[test]
    fn right_in_a_folder() {
        let mut live = Live::new(Index::build(vec![Listing::default()], 0, 0, b""));
        for p in ["/h/a", "/h/a.b", "/h/a/1", "/h/a/2/3", "/h/a0", "/h/b/c", "/h/d", "/ha", "/g/x"] {
            live.put(p.into(), OEnt::new(p.as_bytes(), walk::KIND_FILE, 1, 1));
        }
        let names = |p: &str| live.over_children(p.as_bytes()).0.into_iter().map(|(n, _)| String::from_utf8_lossy(n).into_owned()).collect::<Vec<_>>();
        assert_eq!(names("/h"), ["a", "a.b", "a0", "d"]);
        assert_eq!(live.over_children(b"/h").1, [b"b"], "held only by what's in it");
        assert_eq!(names("/h/a"), ["1"]);
        assert_eq!(names("/"), ["ha"]);
        assert!(names("/h/a/2/3").is_empty());
    }

    /// A recursive event on a mount point (/dev here) doesn't crawl the
    /// mounted volume: it is an entry flagged as a scan flags it.
    #[test]
    fn mount_point_not_crawled() {
        let live = Live::new(Index::build(vec![Listing::default()], 0, 0, b""));
        let f = live.fetch(b"/dev", true);
        assert!(f.scans.is_empty() && f.attrs.is_some_and(|a| a.kind & FLAG_MOUNT != 0));
        assert!(!walk::is_mount(b"/usr/bin") && !walk::is_mount(b"/Users") && walk::is_mount(b"/System/Volumes/Data"));
    }
}
