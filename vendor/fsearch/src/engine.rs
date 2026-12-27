//! The engine: owns the live name index, follows FSEvents, keeps the content
//! index current, and answers searches. The daemon runs one; so can any app
//! that links this crate.

use crate::content::{self, Content, Grep, GrepResult};
use crate::fsevents::{self, HISTORY_DONE, KERNEL_DROPPED, MUST_SCAN_SUBDIRS, USER_DROPPED};
use crate::index::Index;
use crate::live::{Applied, Live};
use crate::query::{Query, Searcher};
use crate::walk::{self, KIND_DIR, Listing, NONE, RawEnt};
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

// Every search scans the whole overlay (~1 ms per 100k entries), and a
// follower starting up replays everything since the save, so fold it into
// the base once it grows: ~1 s of CPU and a ~280 MB write, about hourly on a
// busy disk. Otherwise only twice a day; restart replays FSEvents anyway.
const COMPACT_PENDING: usize = 50_000;
const COMPACT_EVERY: Duration = Duration::from_secs(12 * 3600);
// But not more often than every COMPACT_GAP, unless the overlay's grown far
// past COMPACT_PENDING: a developer's disk (builds, caches) reaches 50,000
// changes in minutes, and every fold rewrites the whole index (2 s of CPU,
// ~280 MB written each time, every 2–4 minutes on one).
const COMPACT_GAP: Duration = Duration::from_secs(20 * 60);
const COMPACT_PENDING_MAX: usize = 400_000;
// (Finder2) What's gone from the base costs a bit an entry, where what's
// added costs memory and a look in every search: it's only folded in for
// itself once it's this share of the base, and never before COMPACT_GAP.
// (Counted with what's added, a big delete, nearly 4 million files, folded the
// index six times in 90 seconds; and a changed file, gone and added, twice.)
const COMPACT_DEAD_SHARE: usize = 8;
const SCAN_THREADS: usize = 8;
const CONTENT_QUIET: Duration = Duration::from_secs(2);
const CONTENT_MAX_WAIT: Duration = Duration::from_secs(300);
/// (Finder2) How long changes wait to be applied together. Something on the
/// disk always changes, most of it again and again (logs, browsers' state):
/// over a minute here, applying each as it came took 286 wake-ups and read
/// 190,000 entries, every 2 seconds 32 and 81,000. A search has them
/// applied first (`Shared::catch_up`), and those who asked to be told
/// (`Engine::on_change`) are told at once. A folder not listed lately
/// doesn't wait either (see `live::Seen`).
const BATCH: Duration = Duration::from_secs(2);
/// For this long after a search, changes are applied as they come: there
/// may be another, for each letter typed.
const SEARCHING: Duration = Duration::from_secs(10);
/// The most a search waits for that, and a reading of the index (folder
/// sizes) that isn't typed for.
const CATCH_UP: Duration = Duration::from_millis(20);
const CATCH_UP_READING: Duration = Duration::from_millis(250);
/// How often a follower checks whether it can take over or reload.
const FOLLOW_EVERY: Duration = Duration::from_secs(10);
/// Seconds before the last known-good moment that a relist also covers.
pub(crate) const SYNC_MARGIN: u32 = 120;
/// How long FSEvents must go without dropping events before the gap is
/// replayed: restarting mid-burst only drops more.
const REPLAY_QUIET: Duration = Duration::from_secs(2);
/// (Finder2) Twice as long after each replay that dropped events too, up to
/// this: what has macOS drop them (a big build, a big delete: it does for
/// anyone listening, however quick) is still going.
const REPLAY_QUIET_MAX: Duration = Duration::from_secs(30);
/// (Finder2) Replays in a row that dropped events before every folder on
/// the disk is checked instead (10-30 s on 12 threads, a minute of CPU,
/// with 8 million entries). What isn't dropped is applied as it comes
/// meanwhile.
const REPLAYS_MAX: u32 = 5;
/// A replay that took longer than this is saved once it's applied (see
/// `apply_loop`).
const LONG_REPLAY: Duration = Duration::from_secs(2);

pub struct Options {
    /// Where the index lives (`index.bin`, `content/`).
    pub dir: PathBuf,
    pub home: String,
    /// Folders never to open. `None` decides from Full Disk Access: without
    /// it, the consent-gated folders are skipped, since opening one pops a
    /// privacy prompt and blocks until someone answers it.
    pub skip: Option<Vec<PathBuf>>,
}

/// One name-search result.
pub struct Found {
    pub path: PathBuf,
    /// `walk::KIND_*` in the low 2 bits, `walk::FLAG_*` above.
    pub kind: u8,
    pub size: u64,
    pub mtime: u32,
    pub score: i32,
}

#[derive(Clone, Default, serde::Serialize)]
pub struct Status {
    #[serde(skip)]
    pub ready: bool,
    pub entries: usize,
    pub dirs: usize,
    pub overlay: usize,
    pub removed: usize,
    pub event_id: u64,
    pub index_bytes: usize,
    pub content_docs: usize,
    pub content_segments: usize,
    pub content_bytes: usize,
    pub content_pending: usize,
    pub full_disk_access: bool,
    /// Writes the index files (false: following another process's).
    pub owner: bool,
    /// (Finder2) The whole disk is being crawled afresh (`Engine::rebuild`):
    /// searches answer from the index as it was meanwhile.
    pub rebuilding: bool,
}

fn found_in(live: &Live, q: &Query) -> Vec<Found> {
    let mut p = Vec::new();
    search_pool()
        .install(|| Searcher { live }.search(q))
        .into_iter()
        .map(|h| {
            let (kind, size, mtime) = match &h.over {
                Some(path) => {
                    let o = live.over[path];
                    p = path.clone();
                    (o.kind, o.size, o.mtime)
                }
                None => {
                    let i = h.idx as usize;
                    live.base.path(i, &mut p);
                    (live.base.kind(i), live.base.size_of(i), live.base.mtime(i))
                }
            };
            Found { path: PathBuf::from(std::ffi::OsStr::from_bytes(&p)), kind, size, mtime, score: h.score }
        })
        .collect()
}

/// (Finder2) A folder the index doesn't hold, listed for a search in it:
/// one on another disk (the crawl doesn't cross into other volumes), or
/// one the crawl skips for want of Full Disk Access (`walk::SKIP`), opened
/// since someone is looking at it. As of when it was listed: it isn't kept
/// up to date, so list it again for a later search.
pub struct Listed {
    pub dir: Vec<u8>,
    /// What it holds, all the way down, and how long listing it took.
    pub entries: usize,
    pub took: Duration,
    live: Live,
}

impl Listed {
    /// List `dir`: the levels from / down to it, each with the one entry
    /// its parent's listing has for the next (as `folder_listings`, but
    /// into other disks and skipped folders too), then all below it.
    pub fn new(dir: &[u8], home: &str) -> Listed {
        let t = Instant::now();
        let dir = crate::live::normalize(dir);
        let comps: Vec<&[u8]> = dir.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
        let (mut ls, mut path, mut whole) = (Vec::new(), b"/".to_vec(), true);
        for (i, &c) in comps.iter().enumerate() {
            let found = walk::list_open(&path).and_then(|l| l.ents.iter().copied().find(|e| &l.names[e.name_off as usize..][..e.name_len as usize] == c));
            let Some(e) = found else {
                whole = false;
                break;
            };
            path = crate::live::join(&path, c);
            let folder = e.kind & 3 == KIND_DIR;
            let child = if folder { i as u32 + 1 } else { NONE };
            // (A disk's own folder is gone into here: not a mount point to stop at.)
            ls.push(Listing { id: i as u32, names: c.to_vec(), ents: vec![RawEnt { name_off: 0, child, kind: e.kind & !walk::FLAG_MOUNT, ..e }] });
            if !folder {
                whole = false;
                break;
            }
        }
        if whole && !comps.is_empty() {
            let k = comps.len() as u32;
            for mut l in walk::scan_open(&dir, EARLY_THREADS) {
                l.id += k;
                for e in l.ents.iter_mut().filter(|e| e.child != NONE) {
                    e.child += k;
                }
                ls.push(l);
            }
        }
        let live = Live::new(Index::build(ls, 0, 0, home.as_bytes()));
        let entries = live.base.n.saturating_sub(comps.len() + 1);
        Listed { dir, entries, took: t.elapsed(), live }
    }
}

/// A folder listed on its own on the first run (see `Shared::with_names`).
struct Early {
    dir: Vec<u8>,
    live: Live,
    /// Its files' content build was asked for.
    indexing: AtomicBool,
}

#[derive(Clone)]
pub struct Engine {
    s: Arc<Shared>,
}

struct Shared {
    live: RwLock<Option<Live>>,
    /// A saved index is still being read in: searches wait for it rather
    /// than answer "indexing".
    loading: (Mutex<bool>, Condvar),
    content: RwLock<Content>,
    home: String,
    dir: PathBuf,
    /// Wakes the apply loop; an empty batch is a no-op wake-up.
    wake: Sender<Vec<fsevents::Event>>,
    save_requested: AtomicBool,
    /// (Finder2) The whole disk to be crawled afresh (`Engine::rebuild`),
    /// and while it is.
    rebuild_requested: AtomicBool,
    rebuilding: AtomicBool,
    content_tx: Sender<Resync>,
    content_rx: Mutex<Option<Receiver<Resync>>>,
    content_pending: AtomicUsize,
    /// Files changed since their folder's last content sync.
    dirty: content::Dirty,
    /// Holding `lock`: this engine writes the index files. Another process
    /// may own them (the daemon, an app); then this one follows: it reads
    /// the saved index, keeps it live in memory, and takes over when the
    /// owner goes away.
    owner: AtomicBool,
    lock: std::fs::File,
    stream: Mutex<Option<fsevents::Stream>>,
    /// Number of the current stream (events carry the one they came from)
    /// and the event id it started from.
    streams: std::sync::atomic::AtomicU32,
    since: AtomicU64,
    /// The stream is still replaying history (until HISTORY_DONE).
    replaying: AtomicBool,
    /// Follower: content dir mtime when its segments were last opened.
    content_seen: Mutex<Option<std::time::SystemTime>>,
    /// First run, until the whole disk is listed: indexes of just the
    /// folders searches asked about (see `with_names`).
    early: Mutex<Vec<Arc<Early>>>,
    /// The content index holds every file it should: false while its first
    /// build runs, when greps read the files directly instead...
    content_ready: AtomicBool,
    /// ...except in these folders, built first from their early indexes.
    content_early: Mutex<Vec<Vec<u8>>>,
    /// (Finder2) Whether changes wait to be applied (see `BATCH`), told when
    /// they have been; and that someone waits for them.
    behind: (Mutex<Behind>, Condvar),
    hurry: AtomicBool,
    /// (Finder2) The last `Engine::status`, for when it can't be read.
    status: Mutex<Status>,
    /// Told the folders of each batch of disk changes (`Engine::on_change`).
    #[allow(clippy::type_complexity)]
    on_change: RwLock<Vec<Box<dyn Fn(&[(&[u8], bool)]) + Send + Sync>>>,
}

/// What isn't applied yet: changes waiting for their batch, and batches
/// applied that the content index hasn't looked at (`Shared::dirty`).
#[derive(Default)]
struct Behind {
    waiting: bool,
    /// Folders held back only while no one's searching (`QUIET_SHARE`).
    held: bool,
    unmarked: usize,
}

fn try_lock(f: &std::fs::File) -> bool {
    unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(f), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn log(msg: impl AsRef<str>) {
    eprintln!("{} {}", crate::query::now_secs(), msg.as_ref());
}

/// Never let indexing download iCloud placeholders: on the calling thread,
/// opening or listing a dataless file fails fast instead of materializing it.
pub fn no_materialize() {
    unsafe extern "C" {
        fn setiopolicy_np(iotype: i32, scope: i32, policy: i32) -> i32;
    }
    // IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES, IOPOL_SCOPE_THREAD, OFF
    unsafe { setiopolicy_np(3, 1, 1) };
}

/// Searches run here, at user-interactive QoS: an app's background executor
/// (or any low-QoS caller) would otherwise put the scan on efficiency cores.
/// Each search gets it here, which notes when (`LAST_SEARCH`).
fn search_pool() -> &'static rayon::ThreadPool {
    LAST_SEARCH.store(now_ns(), Ordering::Relaxed);
    pool()
}

/// When a search last started (`now_ns`): a minute on, the search threads'
/// kept blocks go back (`alloc::drain`) if the warmer didn't send them.
static LAST_SEARCH: AtomicU64 = AtomicU64::new(0);

/// (Finder2) When someone last searched (`now_ns`; not the content index
/// going about its own work, which uses the search threads too).
static SEARCHED: AtomicU64 = AtomicU64::new(0);

fn pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .thread_name(|i| format!("fsearch-search-{i}"))
            .start_handler(|_| {
                unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
                crate::alloc::keep_on_this_thread();
            })
            .build()
            .unwrap()
    })
}

/// The keep-warm window: spin from `WARM_FROM` to `WARM_UNTIL` (`now_ns`).
static WARM_FROM: AtomicU64 = AtomicU64::new(0);
static WARM_UNTIL: AtomicU64 = AtomicU64::new(0);
/// The warmer is parked until the next `keep_warm`.
static WARM_IDLE: AtomicBool = AtomicBool::new(false);

fn now_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn warmer() -> &'static std::thread::Thread {
    static T: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let t = std::thread::Builder::new().name("fsearch-warm".into()).spawn(|| {
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
            loop {
                let (from, until, now) = (WARM_FROM.load(Ordering::SeqCst), WARM_UNTIL.load(Ordering::SeqCst), now_ns());
                if now >= until {
                    WARM_IDLE.store(true, Ordering::SeqCst);
                    if now_ns() >= WARM_UNTIL.load(Ordering::SeqCst) {
                        // Searching stopped: the blocks the search threads
                        // kept go back (`alloc`).
                        if crate::alloc::kept() {
                            pool().spawn_broadcast(|_| crate::alloc::drain());
                        }
                        std::thread::park();
                    }
                    WARM_IDLE.store(false, Ordering::SeqCst);
                } else if now < from {
                    std::thread::park_timeout(Duration::from_nanos(from - now));
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        t.expect("spawn").thread().clone()
    })
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            no_materialize();
            f()
        })
        .expect("spawn");
}

impl Engine {
    /// Start indexing in the background and return at once. Searches wait
    /// while a saved index loads, and answer `Err` while the very first run
    /// builds one.
    pub fn start(mut opts: Options) -> Result<Engine, String> {
        std::fs::create_dir_all(&opts.dir).map_err(|e| e.to_string())?;
        // Home as paths are compared to it: "/h/" put nothing in content scope.
        if opts.home.len() > 1 && opts.home.ends_with('/') {
            opts.home = opts.home.trim_end_matches('/').to_string();
        }
        // One writer per index: a second one would race index writes. The
        // lock dies with the process.
        let lock = std::fs::File::create(opts.dir.join("daemon.lock")).map_err(|e| e.to_string())?;
        let owner = try_lock(&lock);
        let skip: Vec<Vec<u8>> = match opts.skip {
            // ("/a/" is /a; an empty entry would block everything.)
            Some(v) => v.iter().map(|p| crate::live::normalize(p.as_os_str().as_bytes())).filter(|p| !p.is_empty()).collect(),
            None if has_full_disk_access() && std::env::var_os("FSEARCH_RESTRICT").is_none() => Vec::new(),
            None => {
                log("no Full Disk Access: skipping consent-gated folders (grant it to fsearch to index everything)");
                gated(&opts.home)
            }
        };
        if !skip.is_empty() {
            let _ = walk::SKIP.set(skip);
        }
        let dir = opts.dir;
        let loading = Index::load(&dir.join("index.bin"));
        let (tx, rx) = std::sync::mpsc::channel();
        let (ctx, crx) = std::sync::mpsc::channel();
        let content = if owner { Content::open(dir.join("content")) } else { Content::open_shared(dir.join("content")) };
        let content_ready = AtomicBool::new(!owner || !content.segs.is_empty());
        let shared = Arc::new(Shared {
            live: RwLock::new(None),
            loading: (Mutex::new(loading.is_some()), Condvar::new()),
            content: RwLock::new(content),
            home: opts.home,
            dir,
            wake: tx,
            save_requested: AtomicBool::new(false),
            rebuild_requested: AtomicBool::new(false),
            rebuilding: AtomicBool::new(false),
            content_tx: ctx,
            content_rx: Mutex::new(Some(crx)),
            content_pending: AtomicUsize::new(0),
            dirty: Default::default(),
            owner: AtomicBool::new(owner),
            lock,
            stream: Mutex::new(None),
            streams: Default::default(),
            since: AtomicU64::new(0),
            replaying: AtomicBool::new(true),
            content_seen: Mutex::new(None),
            early: Mutex::new(Vec::new()),
            content_ready,
            content_early: Mutex::new(Vec::new()),
            behind: Default::default(),
            hurry: AtomicBool::new(false),
            status: Default::default(),
            on_change: RwLock::new(Vec::new()),
        });
        if owner {
            start_content(&shared);
        }
        let s = shared.clone();
        // Starting the stream (loading CoreServices) and faulting a saved
        // index in take ms each: done once searches run on the index as
        // mapped, so a restart's first answer needn't wait (`fsearch <query>`
        // with no daemon running: 33 -> 27 ms on the M6).
        spawn("fsearch-apply", move || {
            let (live, replay) = match loading {
                Some(b) => {
                    log(format!("loaded {} entries, replaying events since {}", b.n, b.event_id));
                    let from = b.event_id;
                    (Live::lazy(b), Some(from))
                }
                None if owner => {
                    // Watch before scanning so nothing that changes mid-scan
                    // is missed; replaying it afterwards is harmless (diffs
                    // are idempotent).
                    let since = fsevents::current_id();
                    s.watch(since);
                    (Live::lazy(full_build(&s, since)), None)
                }
                None => match wait_for_index(&s) {
                    // The owner is building it; follow once it exists...
                    Some(b) => {
                        s.watch(b.event_id);
                        (Live::lazy(b), None)
                    }
                    // ...or build it, if the owner quit first.
                    None => {
                        let since = fsevents::current_id();
                        s.watch(since);
                        (Live::lazy(full_build(&s, since)), None)
                    }
                },
            };
            *s.live.write().unwrap() = Some(live);
            s.early.lock().unwrap().clear();
            *s.loading.0.lock().unwrap() = false;
            s.loading.1.notify_all();
            // (Finder2) Saved before hard links' sizes were shared: crawled
            // again, once, a minute after starting, searches answering from
            // it meanwhile.
            if owner && replay.is_some() && !s.dir.join(SHARES).exists() {
                let s = s.clone();
                spawn("fsearch-shares", move || {
                    std::thread::sleep(Duration::from_secs(60));
                    log("crawling again: this index counts each hard link in full");
                    s.rebuild_requested.store(true, Ordering::Relaxed);
                    let _ = s.wake.send(Vec::new());
                });
            }
            if let Some(from) = replay {
                // (A save from before event ids were stamped: from now.)
                s.watch(if owner && from == 0 { fsevents::current_id() } else { from });
            }
            if let Some(l) = s.live.read().unwrap().as_ref() {
                l.base.prefault();
            }
            if owner {
                rescan_unskipped(&s);
            }
            apply_loop(&s, rx);
        });
        Ok(Engine { s: shared })
    }

    pub fn home(&self) -> &str {
        &self.s.home
    }

    /// Keep the cores clocked up for `d` from now. After ~20 ms idle macOS
    /// slows them down, and a search then runs 3-6x slower while they ramp
    /// back up; one spinning thread keeps them up, so the next keystroke's
    /// search starts fast. The spinning stops when a search starts (the
    /// search keeps the cores busy itself) and when `d` runs out.
    pub fn keep_warm(&self, d: Duration) {
        let w = warmer();
        let now = now_ns();
        // They stay up for the first few ms anyway.
        WARM_FROM.store(now + 2_000_000, Ordering::SeqCst);
        WARM_UNTIL.store(now + d.as_nanos() as u64, Ordering::SeqCst);
        if WARM_IDLE.load(Ordering::SeqCst) {
            w.unpark();
        }
    }

    /// Read the live index directly (None while the first one builds or a
    /// saved one loads). Changes wait while `f` runs, so keep it short.
    /// (Finder2: added for folder sizes.)
    pub fn with_live<R>(&self, f: impl FnOnce(&Live) -> R) -> Option<R> {
        self.s.catch_up(CATCH_UP_READING, false, true);
        self.s.live.read().unwrap().as_ref().map(f)
    }

    /// Name search.
    pub fn search(&self, q: &Query) -> Result<Vec<Found>, String> {
        WARM_UNTIL.store(0, Ordering::Relaxed);
        SEARCHED.store(now_ns(), Ordering::Relaxed);
        self.s.catch_up(CATCH_UP, false, false);
        let (found, early) = self.s.with_names(q.scope.as_deref(), |live| found_in(live, q))?;
        self.s.index_first(early);
        Ok(found)
    }

    /// (Finder2) Name search in a folder the index doesn't hold, as listed
    /// for it (see `Listed`).
    pub fn search_listed(&self, listed: &Listed, q: &Query) -> Vec<Found> {
        WARM_UNTIL.store(0, Ordering::Relaxed);
        found_in(&listed.live, q)
    }

    /// Content search: `g` is the pattern, `q` narrows which files are read.
    /// The bool says whether the content index answered (false: files were
    /// picked from the name index and read, for folders it doesn't cover).
    pub fn grep(&self, q: &Query, g: &Grep) -> Result<(GrepResult, bool), String> {
        WARM_UNTIL.store(0, Ordering::Relaxed);
        SEARCHED.store(now_ns(), Ordering::Relaxed);
        self.s.catch_up(CATCH_UP, true, false);
        let home = self.s.home.as_bytes();
        let indexed = q.scope.as_ref().is_none_or(|s| content::in_scope(s, home));
        let built = indexed && self.s.content_holds(q.scope.as_deref());
        if built {
            let fresh = self.s.dirty.files(q);
            let c = self.s.content.read().unwrap();
            // A folder the index holds nothing in (one its .gitignore leaves
            // out, say) is read directly, below.
            if q.scope.as_ref().is_none_or(|s| c.holds(s)) {
                // Content search brings its own reader threads; running it
                // here skips waking a pool thread just to hand the work over.
                return Ok((c.search_with(g, q, &fresh), true));
            }
        }
        // Pick files under the lock, read them after releasing it: reading can
        // be slow and a waiting writer would stall every other query.
        let scope = q.scope.as_deref();
        if indexed && !built {
            // The content index's first build is running: read the files it
            // will hold instead, so the answer is complete (and the same).
            // None there: read the folder directly, below, as once built.
            let (docs, early) = self.s.with_names(scope, |live| content::wanted(live, home, scope.unwrap_or(home), true))?;
            if !docs.is_empty() {
                let hold = walk::Hold::new();
                let r = content::grep_unindexed(g, docs, q);
                drop(hold);
                self.s.index_first(early);
                return Ok((r, false));
            }
            self.s.index_first(early);
        }
        let (paths, _) = self.s.with_names(scope, |live| search_pool().install(|| content::scan_paths(live, q.clone_for_scan())))?;
        let _hold = walk::Hold::new();
        Ok((content::verify(g, &paths, q.limit), false))
    }

    /// How it's doing. Never waits: while the index is being written to, or
    /// something waits to (a search going on holds it up), it's as it was
    /// last time. An app asks on its main thread.
    pub fn status(&self) -> Status {
        let mut last = self.s.status.lock().unwrap();
        if let (Ok(l), Ok(c)) = (self.s.live.try_read(), self.s.content.try_read()) {
            *last = Status {
                ready: l.is_some(),
                entries: l.as_ref().map_or(0, |l| l.base.n),
                dirs: l.as_ref().map_or(0, |l| l.base.d),
                overlay: l.as_ref().map_or(0, |l| l.over.len()),
                removed: l.as_ref().map_or(0, |l| l.dead_count),
                event_id: l.as_ref().map_or(0, |l| l.event_id),
                index_bytes: l.as_ref().map_or(0, |l| l.base.bytes()),
                content_docs: c.docs(),
                content_segments: c.segs.len(),
                content_bytes: c.bytes(),
                ..Default::default()
            };
        }
        last.content_pending = self.s.content_pending.load(Ordering::Relaxed);
        last.full_disk_access = walk::SKIP.get().is_none();
        last.owner = self.s.owner();
        last.rebuilding = self.s.rebuilding.load(Ordering::Relaxed) || self.s.rebuild_requested.load(Ordering::Relaxed);
        last.clone()
    }

    /// (Finder2) Crawl the whole disk afresh, as on the first run, and swap
    /// that in for the index (on the background thread; searches answer
    /// from the index as it was meanwhile). False if another process owns
    /// the index, or the first build hasn't finished.
    pub fn rebuild(&self) -> bool {
        if !self.s.owner() || self.s.live.read().unwrap().is_none() {
            return false;
        }
        self.s.rebuild_requested.store(true, Ordering::Relaxed);
        let _ = self.s.wake.send(Vec::new());
        true
    }

    /// The answer while the first index builds, with its progress.
    pub fn indexing(&self) -> String {
        indexing()
    }

    /// Compact and save the name index soon (on the background thread).
    pub fn save(&self) {
        self.s.save_requested.store(true, Ordering::Relaxed);
        let _ = self.s.wake.send(Vec::new());
    }

    /// Have `f` told the folders each batch of disk changes touched (true:
    /// and maybe anything below them), as they come (on the thread applying
    /// them: keep `f` quick). The index may not have them yet: reading it
    /// (`with_live`, a search) has them applied first.
    pub fn on_change(&self, f: impl Fn(&[(&[u8], bool)]) + Send + Sync + 'static) {
        self.s.on_change.write().unwrap().push(Box::new(f));
    }
}

/// (dirs, trees) for the content worker to re-sync.
type Resync = (Vec<Vec<u8>>, Vec<Vec<u8>>);

/// The answer while the first index builds, with its progress.
fn indexing() -> String {
    let n = walk::LISTED.load(Ordering::Relaxed);
    format!("indexing: {:.1}M entries so far (the first run lists the whole disk, ~25s)", n as f64 / 1e6)
}

impl Shared {
    fn live(&self) -> RwLockReadGuard<'_, Option<Live>> {
        let (loading, cv) = &self.loading;
        drop(cv.wait_while(loading.lock().unwrap(), |l| *l).unwrap());
        self.live.read().unwrap()
    }

    fn owner(&self) -> bool {
        self.owner.load(Ordering::Relaxed)
    }

    /// (Finder2) Have the changes waiting for their batch (see `BATCH`)
    /// applied now, and wait for that, `most` at the most; with `content`,
    /// until greps know of them too. Nothing to wait for if none are: a
    /// batch being applied already isn't waited for. Nor are folders held
    /// back meanwhile (see `QUIET_SHARE`), being big, unless `held`: they
    /// come right after.
    fn catch_up(&self, most: Duration, content: bool, held: bool) {
        let (behind, caught_up) = &self.behind;
        let state = behind.lock().unwrap();
        if !state.waiting && !state.held {
            return;
        }
        self.hurry.store(true, Ordering::Relaxed);
        let _ = self.wake.send(Vec::new());
        if state.waiting || held {
            drop(caught_up.wait_timeout_while(state, most, |b| b.waiting || (held && b.held) || (content && b.unmarked > 0)).unwrap());
        }
    }

    fn set_behind(&self, f: impl FnOnce(&mut Behind)) {
        let mut state = self.behind.0.lock().unwrap();
        f(&mut state);
        if !state.waiting {
            // (Whoever waits for more than that looks again.)
            self.behind.1.notify_all();
        }
    }

    /// Have the content index look at these folders and trees again.
    fn resync(&self, r: Resync) {
        // (A follower's content index is its owner's to keep.)
        if self.owner() {
            self.set_behind(|b| b.unmarked += 1);
        }
        let _ = self.content_tx.send(r);
    }

    /// Run `f` on the name index. On the first run, before the whole disk
    /// is listed (~25 s), a search in a folder runs on an index of just
    /// that folder, listed for it: as fast as a tool that only ever scans
    /// that folder, and the same answer the whole index will give. That
    /// index comes back too (see `index_first`).
    fn with_names<R>(&self, scope: Option<&[u8]>, f: impl FnOnce(&Live) -> R) -> Result<(R, Option<Arc<Early>>), String> {
        loop {
            if let Some(live) = self.live().as_ref() {
                return Ok((f(live), None));
            }
            let Some(dir) = scope.filter(|s| s.len() > 1) else { return Err(indexing()) };
            if let Some(early) = self.early(dir) {
                return Ok((f(&early.live), Some(early)));
            }
        }
    }

    /// The early index of a folder holding `dir`, listing `dir` if none
    /// does; None once the whole disk is in.
    fn early(&self, dir: &[u8]) -> Option<Arc<Early>> {
        let mut early = self.early.lock().unwrap();
        if self.live.read().unwrap().is_some() {
            return None;
        }
        if let Some(e) = early.iter().find(|e| under(dir, &e.dir)) {
            return Some(e.clone());
        }
        let t = Instant::now();
        let hold = walk::Hold::new();
        let ls = folder_listings(dir);
        drop(hold);
        let live = Live::new(Index::build(ls, 0, 0, self.home.as_bytes()));
        log(format!("listed {} first: {} entries in {:.2?}", String::from_utf8_lossy(dir), live.base.n, t.elapsed()));
        let e = Arc::new(Early { dir: dir.to_vec(), live, indexing: AtomicBool::new(false) });
        early.push(e.clone());
        Some(e)
    }

    /// Once a search answered from an early index: index the contents of
    /// its folder first (from that index), so its next greps use the index
    /// within seconds instead of reading every file. Not sooner: that
    /// build reads the same files as the answer's direct scan.
    fn index_first(&self, early: Option<Arc<Early>>) {
        if let Some(e) = early
            && self.owner()
            && content::in_scope(&e.dir, self.home.as_bytes())
            && !e.indexing.swap(true, Ordering::Relaxed)
        {
            self.resync((Vec::new(), vec![e.dir.clone()]));
        }
    }

    /// Does the content index hold every file under `scope` (all it should
    /// hold, without one)?
    fn content_holds(&self, scope: Option<&[u8]>) -> bool {
        self.content_ready.load(Ordering::Acquire) || scope.is_some_and(|s| self.content_early.lock().unwrap().iter().any(|f| under(s, f)))
    }

    /// (Re)start the FSEvents stream from `since`, replacing any old one.
    fn watch(&self, since: u64) {
        self.replaying.store(true, Ordering::Relaxed);
        self.since.store(since, Ordering::Relaxed);
        let n = self.streams.fetch_add(1, Ordering::Relaxed) + 1;
        // 10 ms: a change shows in ~12 ms (fseventsd's own delay); at 0.1 s,
        // one made within 0.1 s of another (save then rename) took ~100 ms.
        // (For who's told at once, `Engine::on_change`: the index has them in
        // batches, see `BATCH`.)
        let new = fsevents::watch(since, 0.01, self.wake.clone(), n);
        *self.stream.lock().unwrap() = Some(new);
    }

    /// A follower picks up what the owner wrote: a newer name-index save
    /// (replaying FSEvents from it: true) and content segment changes.
    fn follow(&self) -> bool {
        let path = self.dir.join("index.bin");
        let saved = Index::saved_event_id(&path).unwrap_or(0);
        let ours = self.live.read().unwrap().as_ref().map_or(0, |l| l.base.event_id);
        let mut newer = false;
        if saved > ours
            && let Some(base) = Index::load(&path)
        {
            log(format!("following the owner's save: {} entries, replaying since {}", base.n, base.event_id));
            self.watch(base.event_id);
            *self.live.write().unwrap() = Some(Live::new(base));
            newer = true;
        }
        let cdir = self.dir.join("content");
        let changed = std::fs::metadata(&cdir).and_then(|m| m.modified()).ok();
        let mut seen = self.content_seen.lock().unwrap();
        if changed != *seen {
            *seen = changed;
            *self.content.write().unwrap() = Content::open_shared(cdir);
        }
        newer
    }
}

fn start_content(s: &Arc<Shared>) {
    let Some(rx) = s.content_rx.lock().unwrap().take() else { return };
    let s = s.clone();
    spawn("fsearch-content", move || content_loop(&s, rx));
}

/// A follower takes over the index files once their owner is gone.
fn try_upgrade(s: &Arc<Shared>) -> bool {
    if s.owner() {
        return true;
    }
    if !try_lock(&s.lock) {
        return false;
    }
    s.owner.store(true, Ordering::Relaxed);
    log("took over the index from a previous owner");
    *s.content.write().unwrap() = Content::open(s.dir.join("content"));
    rescan_unskipped(s);
    start_content(s);
    true
}

/// Next to index.bin: the folders it lacks for want of access, one per
/// line (skipped, or refused by macOS).
const SKIPPED: &str = "skipped";

fn note_skipped(dir: &Path) {
    let denied = walk::DENIED.lock().unwrap();
    // (A folder listed early is listed again by the whole-disk crawl.)
    let mut all: Vec<&Vec<u8>> = walk::SKIP.get().into_iter().flatten().chain(denied.iter()).collect();
    all.sort();
    all.dedup();
    let mut out = Vec::new();
    for p in all {
        out.extend_from_slice(p);
        out.push(b'\n');
    }
    if let Err(e) = std::fs::write(dir.join(SKIPPED), out) {
        log(format!("save failed: {e}"));
    }
}

/// Full Disk Access granted since the save: the folders it lacked stay
/// missing, since no FSEvents replay brings them back. Rescan them like a
/// must-scan-subdirs event would; ones still refused carry over to the next
/// save. (A save from before this was recorded rescans the gated folders.)
fn rescan_unskipped(shared: &Shared) {
    let was: Vec<Vec<u8>> = match std::fs::read(shared.dir.join(SKIPPED)) {
        Ok(b) => b.split(|&c| c == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect(),
        Err(_) => gated(&shared.home),
    };
    let mut now = Vec::new();
    for path in was {
        if walk::blocked(&path) {
            continue;
        }
        let readable = std::fs::read_dir(std::ffi::OsStr::from_bytes(&path)).map_or_else(|e| e.raw_os_error() != Some(libc::EPERM), |_| true);
        if readable {
            now.push(fsevents::Event { path, flags: MUST_SCAN_SUBDIRS, id: 0, stream: 0 });
        } else {
            walk::DENIED.lock().unwrap().push(path);
        }
    }
    if now.is_empty() {
        return;
    }
    log(format!("rescanning {} folders the saved index lacked", now.len()));
    let _ = shared.wake.send(now);
    // Saved soon, so the next start doesn't rescan them again.
    shared.save_requested.store(true, Ordering::Relaxed);
}

/// Is `path` `dir` or inside it?
fn under(path: &[u8], dir: &[u8]) -> bool {
    path.starts_with(dir) && (path.len() == dir.len() || path[dir.len()] == b'/')
}

/// Threads for listing one folder a search waits on (the whole-disk crawl
/// pauses meanwhile): on the M6, Linux's 102k entries list in 131 ms on 8,
/// 106 on 12, 95 on 16.
const EARLY_THREADS: usize = 16;

/// Listings for an index of just `dir`: a level from "/" down to it, each
/// with the one entry its parent's listing has for the next, then `dir`'s
/// whole subtree. Where the whole-disk crawl would not descend (a mount
/// point, a file, a missing or skipped folder) the chain stops, and the
/// index has nothing under `dir` either.
fn folder_listings(dir: &[u8]) -> Vec<Listing> {
    let comps: Vec<&[u8]> = dir.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
    let (mut out, mut path) = (Vec::new(), b"/".to_vec());
    for (i, &c) in comps.iter().enumerate() {
        let found = walk::list_one(&path).and_then(|l| l.ents.iter().copied().find(|e| &l.names[e.name_off as usize..][..e.name_len as usize] == c));
        let Some(e) = found else { return out };
        path = crate::live::join(&path, c);
        let descend = e.kind & 3 == KIND_DIR && e.kind & walk::FLAG_MOUNT == 0 && !walk::blocked(&path);
        let child = if descend { i as u32 + 1 } else { NONE };
        out.push(Listing { id: i as u32, names: c.to_vec(), ents: vec![RawEnt { name_off: 0, child, ..e }] });
        if !descend {
            return out;
        }
    }
    let k = comps.len() as u32;
    for mut l in walk::scan(dir, EARLY_THREADS) {
        l.id += k;
        for e in l.ents.iter_mut().filter(|e| e.child != NONE) {
            e.child += k;
        }
        out.push(l);
    }
    out
}

/// The index the owner saves, or None once we took over from an owner that
/// quit before saving one.
fn wait_for_index(s: &Arc<Shared>) -> Option<Index> {
    loop {
        if let Some(b) = Index::load(&s.dir.join("index.bin")) {
            return Some(b);
        }
        if try_upgrade(s) {
            return Index::load(&s.dir.join("index.bin"));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[rustfmt::skip]
const GATED_IN_HOME: &[&str] = &[
    "Desktop", "Documents", "Downloads", "Library/Mobile Documents", "Library/Containers", "Library/Group Containers",
    "Library/CloudStorage", "Pictures/Photos Library.photoslibrary", "Music/Music", "Movies/TV",
];

/// Folders macOS guards with a consent prompt (or that hold other volumes).
pub fn gated(home: &str) -> Vec<Vec<u8>> {
    let home = home.trim_end_matches('/');
    GATED_IN_HOME.iter().map(|d| format!("{home}/{d}").into_bytes()).chain([b"/Volumes".to_vec()]).collect()
}

/// The system TCC database is readable only with Full Disk Access, and
/// trying without it fails immediately (no prompt).
pub fn has_full_disk_access() -> bool {
    std::fs::File::open("/Library/Application Support/com.apple.TCC/TCC.db").is_ok()
}

fn content_pool(threads: usize, qos: libc::qos_class_t) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .start_handler(move |_| unsafe {
            libc::pthread_set_qos_class_self_np(qos, 0);
            no_materialize();
        })
        .build()
        .unwrap()
}

fn content_loop(shared: &Shared, rx: Receiver<Resync>) {
    // Indexing file contents is background work: utility QoS keeps it off
    // the user's way (lower CPU priority and IO tier).
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
    let pool = content_pool(4, libc::qos_class_t::QOS_CLASS_UTILITY);
    let home = shared.home.as_bytes().to_vec();
    // First run, while the whole disk is listed: index the folders searches
    // ask about from their early indexes. (A request that comes as the
    // whole index lands is dropped: the sync of all of home covers it.)
    while shared.live.read().unwrap().is_none() {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((_, dirs)) => {
                for dir in dirs {
                    let Some(e) = shared.early.lock().unwrap().iter().find(|e| e.dir == dir).cloned() else { continue };
                    sync_wants(shared, &pool, content::wants(&e.live, &home, &[], std::slice::from_ref(&dir)));
                    shared.content_early.lock().unwrap().push(dir);
                }
                shared.set_behind(|b| b.unmarked = b.unmarked.saturating_sub(1));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
    // Reconcile all of home once, right away (cheap when nothing changed),
    // then follow along with the name index's changes.
    sync(shared, &pool, &home, &[], std::slice::from_ref(&home));
    shared.content_ready.store(true, Ordering::Release);
    // Per-folder debounce: a folder is processed 2s after its last change,
    // or 5 min after its first pending one if it never goes quiet. A file you
    // save lands in ~2s; files apps rewrite every second (state, logs) cost
    // one reindex per 5 min instead of one per event batch.
    let mut pending: HashMap<(Vec<u8>, bool), (Instant, Instant)> = HashMap::new();
    loop {
        // (Finder2: until the first is due, not a look every 250 ms.)
        let due = |(first, last): &(Instant, Instant)| (*last + CONTENT_QUIET).min(*first + CONTENT_MAX_WAIT);
        let wait = pending.values().map(due).min().map_or(Duration::from_secs(3600), |t| t.saturating_duration_since(Instant::now()));
        match rx.recv_timeout(wait) {
            Ok(first) => {
                let now = Instant::now();
                let mut changed = Vec::new();
                let mut batches = 0;
                for (d, t) in std::iter::once(first).chain(rx.try_iter()) {
                    batches += 1;
                    for key in d.into_iter().map(|p| (p, false)).chain(t.into_iter().map(|p| (p, true))) {
                        // Most of the disk's churn (Library, caches) is outside the indexed area.
                        if content::in_scope(&key.0, &home)
                            || (key.1 && home.starts_with(&key.0) && (key.0.ends_with(b"/") || home[key.0.len()..].starts_with(b"/")))
                        {
                            pending.entry(key.clone()).and_modify(|e| e.1 = now).or_insert((now, now));
                            changed.push(key);
                        }
                    }
                }
                // Until they are synced, searches read their changed files.
                changed.sort();
                changed.dedup();
                let wants = shared.live.read().unwrap().as_ref().map(|l| content::wanted_now(l, &home, &changed));
                if let Some(w) = wants {
                    shared.dirty.mark(&shared.content.read().unwrap(), w);
                }
                shared.set_behind(|b| b.unmarked = b.unmarked.saturating_sub(batches));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let ripe: Vec<(Vec<u8>, bool)> = pending
            .iter()
            .filter(|(_, times)| due(times) <= Instant::now())
            .map(|(k, _)| k.clone())
            .collect();
        if ripe.is_empty() {
            continue;
        }
        let (mut dirs, mut trees) = (Vec::<Vec<u8>>::new(), Vec::<Vec<u8>>::new());
        for k in &ripe {
            pending.remove(k);
            if k.1 { trees.push(k.0.clone()) } else { dirs.push(k.0.clone()) }
        }
        sync(shared, &pool, &home, &dirs, &trees);
        shared.dirty.clear(&ripe);
    }
}

/// Bring the content index in line with the name index for these folders
/// (direct children) and trees.
fn sync(shared: &Shared, pool: &rayon::ThreadPool, home: &[u8], dirs: &[Vec<u8>], trees: &[Vec<u8>]) {
    let wants = {
        let g = shared.live.read().unwrap();
        let Some(live) = g.as_ref() else { return };
        content::wants(live, home, dirs, trees)
    };
    sync_wants(shared, pool, wants);
}

/// `sync`, given what the name index wants.
fn sync_wants(shared: &Shared, pool: &rayon::ThreadPool, wants: Vec<(Vec<u8>, bool, content::Docs)>) {
    let t = Instant::now();
    // (A folder built early leaves segments behind; the build is still the first.)
    let first = !shared.content_ready.load(Ordering::Acquire);
    let todo = shared.content.write().unwrap().diff(wants);
    if todo.is_empty() {
        return;
    }
    let n = todo.len();
    shared.content_pending.store(n, Ordering::Relaxed);
    // A first build (fresh install, format change) is a one-time wait the
    // user is watching: 8 threads at user-initiated QoS. Each thread keeps
    // its next files opened ahead, and past 8 threads those opens only
    // contend in the kernel. Measured on HOME (730k files, M4 Max, with
    // speed-content's open-ahead build): 99-155 s on the 4 utility threads;
    // 8 threads 17.2-17.5 s (61 s system CPU), 12 threads 22.0-24.3 s, 16
    // threads 27.2-30.1 s (250-300 s system CPU).
    let fast;
    let pool = if first {
        let threads = std::thread::available_parallelism().map_or(8, |n| n.get()).min(8);
        fast = content_pool(threads, libc::qos_class_t::QOS_CLASS_USER_INITIATED);
        &fast
    } else {
        pool
    };
    build_batches(shared, pool, &todo);
    drop(todo);
    // Keep the segment count small: merge size tiers of 8.
    loop {
        let plan = shared.content.read().unwrap().merge_plan();
        let Some(ids) = plan else { break };
        let (dir, id) = {
            let mut c = shared.content.write().unwrap();
            (c.dir.clone(), c.alloc_id())
        };
        let merged = {
            let c = shared.content.read().unwrap();
            pool.install(|| content::merge(&dir, id, &c.segments(&ids)))
        };
        match merged {
            Some(seg) => shared.content.write().unwrap().replace(&ids, seg),
            None => break,
        }
    }
    if n > 100 {
        log(format!("content: indexed {n} files in {:.2?}", t.elapsed()));
    }
    release_memory();
}

/// Build `todo` into segments one batch (`Docs::batches`) at a time, each
/// pushed when done. Two in flight overlapped one's single-threaded tail
/// with the next one's reads: on the M6 (Linux, ABBA n=10) 3.07 s instead
/// of 3.33, but a first-run peak of 616 MB instead of 375.
fn build_batches(shared: &Shared, pool: &rayon::ThreadPool, todo: &content::Docs) {
    let dir = shared.content.read().unwrap().dir.clone();
    for range in todo.batches() {
        walk::yield_to_searches();
        let id = shared.content.write().unwrap().alloc_id();
        if let Some(seg) = pool.install(|| content::build_segment(&dir, id, todo, range.clone())) {
            shared.content.write().unwrap().push(seg);
        }
        shared.content_pending.fetch_sub(range.len(), Ordering::Relaxed);
    }
}

/// (Finder2) In the index's folder once a crawl has been saved whose
/// hard-linked files' sizes are shared among their names (`walk`): an
/// index from before that is crawled again, once, in the background.
const SHARES: &str = "shares";

fn full_build(shared: &Shared, event_id: u64) -> Index {
    let t = Instant::now();
    let started = crate::query::now_secs();
    let ls = walk::scan_disk(SCAN_THREADS);
    let idx = Index::build(ls, event_id, started, shared.home.as_bytes());
    let path = shared.dir.join("index.bin");
    let saved = idx.save(&path);
    if let Err(e) = &saved {
        log(format!("save failed: {e}"));
    } else {
        let _ = std::fs::write(shared.dir.join(SHARES), b"");
    }
    note_skipped(&shared.dir);
    log(format!("indexed {} entries in {:.2?}", idx.n, t.elapsed()));
    release_memory();
    // Re-map from the file so the index is clean, evictable page cache
    // rather than anonymous memory. (After a failed save the file is older.)
    if saved.is_ok() { Index::load(&path).unwrap_or(idx) } else { idx }
}

unsafe extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

/// Hand freed allocator memory back to the OS after big transient work
/// (index builds, content batches) instead of letting malloc cache it.
fn release_memory() {
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

/// (Finder2) Asked for (`Engine::rebuild`): the whole disk crawled afresh
/// and swapped in, searches answering from the index as it was meanwhile.
/// What changes during the crawl waits in the apply loop's channel and is
/// applied after (diffs are idempotent), as on the first run; then the
/// content index syncs all of home against it.
fn rebuild_all(shared: &Shared) {
    log("rebuilding the index, as asked");
    shared.rebuilding.store(true, Ordering::Relaxed);
    shared.rebuild_requested.store(false, Ordering::Relaxed);
    walk::LISTED.store(0, Ordering::Relaxed);
    walk::DENIED.lock().unwrap().clear();
    let idx = full_build(shared, fsevents::current_id());
    let live = Live::new(idx);
    *shared.live.write().unwrap() = Some(live);
    shared.rebuilding.store(false, Ordering::Relaxed);
    shared.resync((Vec::new(), vec![b"/".to_vec()]));
    shared.on_change.read().unwrap().iter().for_each(|f| f(&[(&b"/"[..], true)]));
}

fn compact(shared: &Shared, why: &str) {
    let t = Instant::now();
    let home = shared.home.as_bytes();
    let path = shared.dir.join("index.bin");
    // (Laid out under the read lock: searches go on. Nothing else changes
    // the index but this thread.)
    let read = || {
        let g = shared.live.read().unwrap();
        let live = g.as_ref().unwrap();
        (live.lay_out(), live.event_id, live.synced_at)
    };
    let (laid, eid, synced) = read();
    let saved = Index::save_laid(laid, eid, synced, home, &path);
    if let Err(e) = &saved {
        log(format!("save failed: {e}"));
    }
    note_skipped(&shared.dir);
    // (After a failed save the file is older: folded in memory instead.)
    let idx = saved.ok().and_then(|()| Index::load(&path)).unwrap_or_else(|| {
        let (laid, eid, synced) = read();
        Index::in_memory(laid, eid, synced, home)
    });
    let n = idx.n;
    let mut new = Live::new(idx);
    {
        let mut live = shared.live.write().unwrap();
        // (It's the same index: which folders it holds is still known.)
        new.seen = live.as_mut().map(|l| std::mem::take(&mut l.seen)).unwrap_or_default();
        *live = Some(new);
    }
    release_memory();
    log(format!("compacted to {n} entries in {:.2?} ({why})", t.elapsed()));
}

/// FSEvents lost track of / (dropped events, or no history back to our
/// save): relist every folder modified since we were last in sync, plus the
/// folders of indexed text files edited since (an edit in place doesn't
/// touch its folder). Seconds, instead of recrawling the whole disk.
/// (Finder2) Of all else edited in place, nothing's found: with events on
/// their way still (not `settled`), the index isn't as of now for it.
fn relist_changed(shared: &Shared, why: &str, flags: u32, settled: bool) {
    let t = Instant::now();
    let (started, as_of) = (crate::query::now_secs(), fsevents::current_id());
    // synced_at 0 (unknown) relists everything: a full crawl, done in place.
    let (from, mut dirs) = {
        let g = shared.live.read().unwrap();
        let live = g.as_ref().unwrap();
        let from = live.synced_at.saturating_sub(SYNC_MARGIN);
        (from, live.changed_dirs(from))
    };
    dirs.extend(shared.content.read().unwrap().changed_dirs(from));
    dirs.sort();
    dirs.dedup();
    let stat_time = t.elapsed();
    // Disk reads under the read lock, one folder per write, so searches keep
    // answering meanwhile.
    for d in &dirs {
        let f = shared.live.read().unwrap().as_ref().unwrap().fetch(d, false);
        shared.live.write().unwrap().as_mut().unwrap().apply(f);
    }
    let trees = {
        let mut g = shared.live.write().unwrap();
        let live = g.as_mut().unwrap();
        live.synced_at = started;
        if settled {
            live.event_id = live.event_id.max(as_of);
        }
        std::mem::take(&mut live.trees)
    };
    let n = dirs.len();
    shared.resync((dirs, trees));
    shared.on_change.read().unwrap().iter().for_each(|f| f(&[(&b"/"[..], true)]));
    log(format!(
        "FSEvents lost track of / ({why}, flags {flags:#x}): relisted {n} folders changed since {from} in {:.2?} ({stat_time:.2?} checking)",
        t.elapsed()
    ));
}

/// Folders are listed again as their events come, but a folder may spend
/// at most 1/RELIST_SHARE of the time being listed, running at most
/// RELIST_AHEAD ahead of that: a folder changed a few times in a row
/// (save, rename, delete) is listed each time, while a hot one of 5000
/// entries (2.2 ms a listing) settles at ~9 listings a second.
const RELIST_SHARE: u32 = 50;
const RELIST_AHEAD: Duration = Duration::from_millis(2500);
/// (Finder2) And while no one's searching, 1/QUIET_SHARE of the time, but
/// at least every QUIET_MOST. What's always changing is mostly the same few
/// big folders (the temporary one, 3400 entries, 10 ms a listing at this
/// thread's priority; a browser's cache, 22,000 and 90 ms), and listing them
/// was most of what this thread did. A search has them listed.
const QUIET_SHARE: u32 = 1000;
const QUIET_MOST: Duration = Duration::from_secs(30);

/// This thread's processor time so far.
fn thread_time() -> Duration {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Folders whose events wait because they were listed a lot lately.
#[derive(Default)]
struct Pace {
    /// Per folder: when the time its listings may take is paid for (listing
    /// time x RELIST_SHARE, from when it was listed).
    /// And when it is at QUIET_SHARE.
    paid: HashMap<Vec<u8>, (Instant, Instant)>,
    /// Is no one searching?
    quiet: bool,
    /// Folders waiting for that: (recursive, oldest event id).
    held: HashMap<Vec<u8>, (bool, u64)>,
    /// `paid`'s size after it was last pruned of folders paid up.
    kept: usize,
}

impl Pace {
    /// From when `dir` may be listed (None: at any time).
    fn free_at(&self, dir: &[u8]) -> Option<Instant> {
        let &(paid, quiet) = self.paid.get(dir)?;
        let ahead = paid.checked_sub(RELIST_AHEAD);
        if self.quiet { ahead.max(Some(quiet)) } else { ahead }
    }

    fn free(&self, dir: &[u8], now: Instant) -> bool {
        self.free_at(dir).is_none_or(|t| t <= now)
    }

    /// Hold back the folders of `dirs` that ran too far ahead; add the held
    /// ones now free, unless they're for the next round.
    fn sort(&mut self, dirs: &mut HashMap<Vec<u8>, (bool, u64)>, now: Instant, next: bool) {
        let early: Vec<Vec<u8>> = dirs.keys().filter(|d| !self.free(d, now)).cloned().collect();
        for d in early {
            let (r, id) = dirs.remove(&d).unwrap();
            let h = self.held.entry(d).or_insert((r, id));
            *h = (h.0 | r, h.1.min(id));
        }
        if next {
            return;
        }
        let due: Vec<Vec<u8>> = self.held.keys().filter(|d| self.free(d, now)).cloned().collect();
        for d in due {
            let (r, id) = self.held.remove(&d).unwrap();
            let e = dirs.entry(d).or_insert((r, id));
            *e = (e.0 | r, e.1.min(id));
        }
    }

    /// `dir` was listed, in `took`, and `cpu` of it this thread's work: what
    /// counts while no one's searching (not a wait for the disk or a core,
    /// nor the scan of what's new in it, once).
    fn listed(&mut self, dir: &[u8], took: Duration, cpu: Duration, now: Instant) {
        if self.paid.len() > 2 * self.kept.max(2048) {
            self.paid.retain(|_, (paid, quiet)| *paid.max(quiet) > now);
            self.kept = self.paid.len();
        }
        // (A listing that also scanned a big new subfolder holds it 1 s at most.)
        let from = self.paid.get(dir).map_or(now, |&(t, _)| t.max(now));
        let paid = (from + took * RELIST_SHARE).min(now + RELIST_AHEAD + Duration::from_secs(1));
        self.paid.insert(dir.to_vec(), (paid, now + (cpu * QUIET_SHARE).min(QUIET_MOST)));
    }

    /// Until the first held folder is free; or, with no one searching, has
    /// been for as long as a batch waits: it goes with the next one.
    fn wait(&self, now: Instant) -> Option<Duration> {
        let with_next = if self.quiet { BATCH } else { Duration::ZERO };
        self.held.keys().map(|d| self.free_at(d).map_or(Duration::ZERO, |t| (t + with_next).saturating_duration_since(now))).min()
    }

    /// Event ids from this one on are not all applied yet.
    fn floor(&self) -> u64 {
        self.held.values().map(|h| h.1).min().unwrap_or(u64::MAX)
    }
}

/// How long to go without drops before replaying, `replays` in a row having
/// dropped events already.
fn replay_quiet(replays: u32) -> Duration {
    REPLAY_QUIET.saturating_mul(2u32.saturating_pow(replays)).min(REPLAY_QUIET_MAX)
}

/// Whether to fold the overlay into the base now, and why: `over` entries
/// added and `dead` gone since the last fold, `since` ago, of a base of `n`;
/// `stale`: something's been applied since.
fn fold_due(over: usize, dead: usize, n: usize, stale: bool, since: Duration) -> Option<&'static str> {
    if over > COMPACT_PENDING_MAX {
        return Some("a great many changes");
    }
    if since <= COMPACT_GAP {
        return None;
    }
    if over > COMPACT_PENDING {
        Some("many changes")
    } else if dead > (n / COMPACT_DEAD_SHARE).max(COMPACT_PENDING) {
        Some("much of it gone")
    } else {
        (stale && since > COMPACT_EVERY).then_some("twice a day")
    }
}

/// macOS's utility QoS for this thread: upkeep, run on efficiency cores
/// when it can (applying changes, folding them in), not as if the user
/// waited on it.
fn utility_qos() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_UTILITY: u32 = 0x11;
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
}

/// (Finder2) Changes not applied yet, waiting for more (see `BATCH`).
#[derive(Default)]
struct Batch {
    /// Per folder: (recursive, oldest event id).
    dirs: HashMap<Vec<u8>, (bool, u64)>,
    /// The flags events for / came with.
    root_flags: u32,
    /// When its first event came.
    from: Option<Instant>,
}

impl Batch {
    /// Until it's due, if there's one.
    fn wait(&self) -> Option<Duration> {
        self.from.map(|t| BATCH.saturating_sub(t.elapsed()))
    }
}

/// What `Behind` says of these.
fn waits(batch: &Batch, pace: &Pace) -> (bool, bool) {
    (batch.from.is_some(), pace.quiet && !pace.held.is_empty())
}

fn apply_loop(shared: &Arc<Shared>, rx: Receiver<Vec<fsevents::Event>>) {
    utility_qos();
    let mut last_save = Instant::now();
    let mut last_follow = Instant::now();
    // As FSEvents reports it: real (a temp dir's /var is /private/var).
    let real = shared.dir.canonicalize().unwrap_or_else(|_| shared.dir.clone());
    let ours = real.as_os_str().as_bytes();
    // Events fseventsd dropped before we read them: (replay from, last drop).
    let mut gap: Option<(u64, Instant)> = None;
    // Replays in a row that dropped again; after `REPLAYS_MAX`, a relist.
    let mut replays = 0;
    let mut pace = Pace::default();
    let mut batch = Batch::default();
    // A long replay at the start (what changed since the index was saved) is
    // saved as soon as it's all applied: else every start replays it again,
    // longer each time, until 50,000 changes or 12 hours have passed in one
    // run. Not a replay of what's dropped later on: that's seconds' worth,
    // and saved with the rest.
    let mut starting = shared.replaying.load(Ordering::Relaxed);
    let mut replay_started = starting.then(Instant::now);
    let mut save_when_applied: Option<u64> = None;
    // The newest event that's come. (Finder2) A replay's don't come in
    // order, nor before what's new meanwhile: it's only once a replay's done
    // that all before this one have come too, and the index can be said to
    // be as of it. (Said and saved sooner, what the replay had yet to bring
    // was lost for good if F2 quit before the next save.)
    let mut newest = 0;
    loop {
        let wait = if gap.is_some() { Duration::from_millis(250) } else { Duration::from_secs(60) };
        let wait = pace.wait(Instant::now()).into_iter().chain(batch.wait()).fold(wait, Duration::min);
        let mut events = match rx.recv_timeout(wait) {
            Ok(b) => b,
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        events.extend(rx.try_iter().flatten());
        if shared.owner() && shared.rebuild_requested.load(Ordering::Relaxed) {
            // (Nor does a search wait for what comes after all that.)
            shared.set_behind(|b| (b.waiting, b.held) = (false, false));
            rebuild_all(shared);
        }
        // The owner wrote the index files: a follower picks that up now
        // rather than at its next periodic check.
        let owner_wrote = events.iter().any(|e| under(&e.path, ours));
        // (A replay's applied as it comes, to be done with it.)
        let replaying = shared.replaying.load(Ordering::Relaxed);
        let mut unseen = false;
        if !events.is_empty() {
            let mut came: HashMap<Vec<u8>, bool> = HashMap::new();
            batch.from.get_or_insert_with(Instant::now);
            let applied = shared.live.read().unwrap().as_ref().map_or(0, |l| l.event_id);
            let current = shared.streams.load(Ordering::Relaxed);
            for e in events {
                if e.path == b"/" && e.flags & MUST_SCAN_SUBDIRS != 0 {
                    // fseventsd still logged what it dropped for us (a kernel
                    // drop never reached it): replay from the last event we
                    // did get, once the drops stop; a drop during a replay
                    // starts that replay over. A replaced stream's drop is
                    // covered by the stream that replaced it.
                    if e.flags & (USER_DROPPED | KERNEL_DROPPED) == USER_DROPPED {
                        if e.stream == current {
                            let from = if shared.replaying.load(Ordering::Relaxed) { shared.since.load(Ordering::Relaxed) } else { newest.max(applied) };
                            gap = Some((gap.map_or(from, |(g, _)| g.min(from)), Instant::now()));
                        }
                        continue;
                    }
                    batch.root_flags |= e.flags;
                }
                // (What's left of a replaced stream's is applied, and that's
                // all: the one that replaced it brings the same again.)
                let left_over = e.stream != current;
                if !left_over {
                    newest = newest.max(e.id);
                }
                if e.flags & HISTORY_DONE != 0 {
                    if left_over {
                        continue;
                    }
                    log("replay done");
                    if replay_started.take().is_some_and(|t| t.elapsed() > LONG_REPLAY) {
                        save_when_applied = Some(newest);
                    }
                    shared.replaying.store(false, Ordering::Relaxed);
                    if gap.is_none() {
                        (replays, starting) = (0, false);
                    }
                    continue;
                }
                let (dir, deep) = (crate::live::normalize(&e.path), e.flags & MUST_SCAN_SUBDIRS != 0);
                *came.entry(dir.clone()).or_default() |= deep;
                let d = batch.dirs.entry(dir).or_insert((false, e.id));
                *d = (d.0 | deep, d.1.min(e.id));
            }
            // (See `Seen`.)
            unseen = {
                let g = shared.live.read().unwrap();
                let live = g.as_ref().unwrap();
                came.iter().any(|(p, &deep)| !deep && !live.seen.has(p) && !walk::blocked(p))
            };
            // Told at once: a window showing the folder reads the disk.
            let hooks = shared.on_change.read().unwrap();
            if !hooks.is_empty() && !came.is_empty() {
                let changed: Vec<(&[u8], bool)> = came.iter().map(|(p, &deep)| (p.as_slice(), deep)).collect();
                hooks.iter().for_each(|f| f(&changed));
            }
        }
        // Applied now, or with what comes in the next moments. (Not kept
        // waiting past dropped events or an owner's save: which events are
        // in the index is counted from there.)
        let now = Instant::now();
        // (0: none yet.)
        let searched = SEARCHED.load(Ordering::Relaxed);
        let searching = searched > 0 && now_ns().saturating_sub(searched) < SEARCHING.as_nanos() as u64;
        let hurry = shared.hurry.swap(false, Ordering::Relaxed);
        // (Nor held back while the start's replay is still to be saved.)
        pace.quiet = !hurry && !searching && !replaying && gap.is_none() && save_when_applied.is_none();
        let at_once = hurry || searching || replaying || unseen || gap.is_some() || (owner_wrote && !shared.owner());
        let due = [pace.wait(now), batch.wait()].into_iter().flatten().any(|w| w.is_zero());
        let Batch { mut dirs, root_flags, from } = if at_once || due { std::mem::take(&mut batch) } else { Batch::default() };
        shared.set_behind(|b| b.waiting |= batch.from.is_some());
        let mut rebuild = false;
        // (A search gets what's waiting first, then what was held back.)
        pace.sort(&mut dirs, now, hurry && searching && from.is_some());
        // What the index is as of, once `dirs` are applied: with a gap, only
        // up to its start; with folders held back, up to their first event;
        // and no further while there are more waiting.
        let upto = newest.min(pace.floor().saturating_sub(1));
        let more = batch.from.is_some() || shared.replaying.load(Ordering::Relaxed);
        let as_of = |id: u64| match gap {
            Some((from, _)) => id.min(from),
            None if more => id,
            None => id.max(upto),
        };
        if !dirs.is_empty() {
            let mut trees = Vec::new();
            // Read the disk under the read lock, then apply in memory: a
            // search never waits on a folder listing or a new subtree's scan.
            let fetched: Vec<_> = {
                let g = shared.live.read().unwrap();
                let live = g.as_ref().unwrap();
                dirs.iter()
                    .map(|(p, &(recursive, _))| {
                        let (t, cpu) = (Instant::now(), thread_time());
                        let f = live.fetch(p, recursive);
                        pace.listed(p, t.elapsed(), thread_time() - cpu, now);
                        f
                    })
                    .collect()
            };
            {
                let mut g = shared.live.write().unwrap();
                let live = g.as_mut().unwrap();
                for f in fetched {
                    if let Applied::Rebuild = live.apply(f) {
                        rebuild = true;
                    }
                }
                live.event_id = as_of(live.event_id);
                trees.append(&mut live.trees);
            }
            let (rec, flat): (Vec<_>, Vec<_>) = dirs.into_iter().partition(|(_, (r, _))| *r);
            trees.extend(rec.into_iter().map(|(p, _)| p));
            shared.resync((flat.into_iter().map(|(p, _)| p).collect(), trees));
        }
        // (Whoever waited for these has them.)
        shared.set_behind(|b| (b.waiting, b.held) = waits(&batch, &pace));
        // (A replay's last word, that it's done, brings no folder with it.)
        let id = shared.live.read().unwrap().as_ref().unwrap().event_id;
        if as_of(id) != id {
            shared.live.write().unwrap().as_mut().unwrap().event_id = as_of(id);
        }
        let replay = gap.filter(|(_, at)| at.elapsed() >= replay_quiet(replays)).map(|(from, _)| from);
        if rebuild || (replay.is_some() && replays >= REPLAYS_MAX) {
            let why = match root_flags {
                f if f & KERNEL_DROPPED != 0 => "kernel dropped events",
                0 => "events dropped again while replaying",
                _ => "history unavailable",
            };
            let replaying = shared.replaying.load(Ordering::Relaxed);
            let settled = !replaying && pace.held.is_empty();
            relist_changed(shared, why, root_flags, settled);
            // (At the start it's saved, as a long replay is: else the next
            // start goes through all of that again. Once that replay's done,
            // if it isn't.)
            if starting && !replaying {
                save_when_applied = Some(if settled { 0 } else { newest });
                starting = false;
            }
            (gap, replays) = (None, 0);
        } else if let Some(from) = replay {
            log(format!("FSEvents dropped events before we read them: replaying from {from}"));
            shared.watch(from);
            if starting {
                replay_started.get_or_insert_with(Instant::now);
            }
            (gap, replays) = (None, replays + 1);
        } else if from.is_some() && batch.from.is_none() && gap.is_none() && !shared.replaying.load(Ordering::Relaxed) {
            // Everything up to this batch is applied (a change's event can
            // trail it by the stream latency, and a folder be held back for
            // QUIET_MOST; relisting keeps a margin).
            shared.live.write().unwrap().as_mut().unwrap().synced_at = crate::query::now_secs();
        }
        if let Some(l) = shared.live.read().unwrap().as_ref() {
            l.names_cache.trim_if_idle(Duration::from_secs(60));
        }
        if now_ns().saturating_sub(LAST_SEARCH.load(Ordering::Relaxed)) > 60_000_000_000 && crate::alloc::kept() {
            pool().spawn_broadcast(|_| crate::alloc::drain());
        }
        if !shared.owner() && (owner_wrote || last_follow.elapsed() > FOLLOW_EVERY) {
            last_follow = Instant::now();
            if try_upgrade(shared) {
                // (What the last owner's index lacked is applied before it's
                // saved: it says there what it lacks.)
                continue;
            }
            if shared.follow() {
                // (Replaying from its save, which is before any gap.)
                gap = None;
            }
        }
        if !shared.owner() {
            continue;
        }
        let (due, applied) = {
            let g = shared.live.read().unwrap();
            let live = g.as_ref().unwrap();
            let stale = live.event_id != live.base.event_id;
            (fold_due(live.over.len(), live.dead_count, live.base.n, stale, last_save.elapsed()), live.event_id)
        };
        // (With what came before that was asked.)
        let asked = batch.from.is_none() && shared.save_requested.swap(false, Ordering::Relaxed);
        let replayed = save_when_applied.is_some_and(|upto| applied >= upto);
        let why = if replayed { Some("what changed since the last run") } else { due.or(asked.then_some("as asked")) };
        if let Some(why) = why {
            // (Whatever it's for, all that's applied is saved.)
            save_when_applied = save_when_applied.filter(|&upto| applied < upto);
            shared.set_behind(|b| (b.waiting, b.held) = (false, false));
            compact(shared, why);
            shared.set_behind(|b| (b.waiting, b.held) = waits(&batch, &pace));
            last_save = Instant::now();
        }
    }
}

/// Default data dir: `~/Library/Application Support/FSearch`.
pub fn default_dir(home: &str) -> PathBuf {
    Path::new(home).join("Library/Application Support/FSearch")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine that follows (the lock is held for good, so it never
    /// crawls the disk). walk::SKIP is set once per process, so every test
    /// passes the same list: folders that don't exist, written oddly.
    fn follower(name: &str, home: &str) -> Engine {
        let d = std::env::temp_dir().join(format!("fsearch-engine-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let held = std::fs::File::create(d.join("daemon.lock")).unwrap();
        assert!(try_lock(&held));
        std::mem::forget(held);
        let skip = Some(vec![PathBuf::from("/nonexistent-fsearch-skip/"), PathBuf::new()]);
        let e = Engine::start(Options { dir: d.clone(), home: home.into(), skip }).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        e
    }

    /// Home written with a trailing slash is home: content scope and the
    /// gated folders compare paths to it.
    #[test]
    fn home_with_trailing_slash() {
        assert_eq!(gated("/h/")[0], b"/h/Desktop");
        assert_eq!(follower("home", "/h//").home(), "/h");
    }

    /// When the overlay's folded in: a big delete waits its turn, however
    /// big; a changed file counts once; and only a great many additions
    /// can't wait.
    #[test]
    fn when_to_fold() {
        let (min, n) = (Duration::from_secs(60), 8_000_000);
        assert_eq!(fold_due(0, 3_000_000, n, true, min), None);
        assert_eq!(fold_due(0, 3_000_000, n, true, 21 * min), Some("much of it gone"));
        assert_eq!(fold_due(60_000, 60_000, n, true, 19 * min), None);
        assert_eq!(fold_due(60_000, 60_000, n, true, 21 * min), Some("many changes"));
        assert_eq!(fold_due(30_000, 30_000, n, true, 21 * min), None);
        assert_eq!(fold_due(400_001, 0, n, true, min), Some("a great many changes"));
        assert_eq!(fold_due(10, 10, n, true, 13 * 60 * min), Some("twice a day"));
        assert_eq!(fold_due(0, 0, n, false, 13 * 60 * min), None);
        // (A small disk isn't folded every 20 minutes for a few gone.)
        assert_eq!(fold_due(0, 40_000, 100_000, true, 21 * min), None);
    }

    /// Each replay that drops events again waits longer for the next.
    #[test]
    fn replays_back_off() {
        assert_eq!([0, 1, 2, 3, 4, 99].map(|n| replay_quiet(n).as_secs()), [2, 4, 8, 16, 30, 30]);
    }

    /// The apply loop, on an index of `root`, told by the test of what
    /// changed as FSEvents would: (folder, event id, flags, stream).
    struct Told {
        shared: Arc<Shared>,
        tx: Sender<Vec<fsevents::Event>>,
        stream: u32,
        _engine: Engine,
    }

    impl Told {
        fn new(name: &str, root: &[u8], replaying: bool) -> Told {
            let engine = follower(name, "/h");
            let shared = engine.s.clone();
            *shared.live.write().unwrap() = Some(Live::new(crate::live::tests::base_for(root)));
            shared.replaying.store(replaying, Ordering::Relaxed);
            let stream = shared.streams.fetch_add(1, Ordering::Relaxed) + 1;
            let (tx, rx) = std::sync::mpsc::channel();
            let s = shared.clone();
            std::thread::spawn(move || apply_loop(&s, rx));
            Told { shared, tx, stream, _engine: engine }
        }

        fn tell(&self, path: &[u8], id: u64, flags: u32, stream: u32) {
            self.tx.send(vec![fsevents::Event { path: path.to_vec(), flags, id, stream }]).unwrap();
        }

        fn as_of(&self) -> u64 {
            self.shared.live.read().unwrap().as_ref().unwrap().event_id
        }

        /// Whether it comes true, within 5 seconds.
        fn comes(&self, true_now: impl Fn(&Live) -> bool) -> bool {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                if true_now(self.shared.live.read().unwrap().as_ref().unwrap()) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fsearch-told-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    /// While history's replayed, in no order, the index isn't said to be as
    /// of any of it: only once that's done, by the stream that's on now.
    #[test]
    fn as_of_once_replayed() {
        let d = scratch("replay");
        let root = d.as_os_str().as_bytes();
        let t = Told::new("replay", root, true);
        let has = |name: &str| {
            let p = crate::live::join(root, name.as_bytes());
            move |l: &Live| l.over.contains_key(&p)
        };
        let made = |name: &str, id, stream| {
            std::fs::write(d.join(name), "x").unwrap();
            t.tell(root, id, 0, stream);
        };
        made("a", 900, t.stream);
        assert!(t.comes(has("a")));
        assert_eq!(t.as_of(), 0, "older ones may be on their way");
        // (A replaced stream's: applied, but what it says is done isn't.)
        made("b", 950, t.stream - 1);
        t.tell(b"/", 0, HISTORY_DONE, t.stream - 1);
        assert!(t.comes(has("b")));
        assert_eq!(t.as_of(), 0);
        t.tell(root, 40, 0, t.stream);
        t.tell(b"/", 0, HISTORY_DONE, t.stream);
        assert!(t.comes(|l| l.event_id == 900));
        // From then on, as they come.
        made("c", 960, t.stream);
        assert!(t.comes(|l| l.event_id == 960) && t.comes(has("c")));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Every folder that's changed is listed when events are dropped. What
    /// that can't find (files edited in place) may be in a replay that's not
    /// done: only then is the index as of the newest.
    #[test]
    fn as_of_once_relisted() {
        let d = scratch("relist");
        let root = d.as_os_str().as_bytes();
        let t = Told::new("relist", root, true);
        // (Nothing on the disk is newer than that, so nothing's listed.)
        let far = crate::query::now_secs() + 10_000;
        let dropped = |id| {
            t.shared.live.write().unwrap().as_mut().unwrap().synced_at = far;
            t.tell(b"/", id, MUST_SCAN_SUBDIRS | KERNEL_DROPPED, t.stream);
            assert!(t.comes(|l| l.synced_at < far));
        };
        dropped(900);
        assert_eq!(t.as_of(), 0);
        t.tell(b"/", 0, HISTORY_DONE, t.stream);
        assert!(t.comes(|l| l.event_id == 900));
        let now = fsevents::current_id();
        dropped(901);
        assert!(t.comes(|l| l.event_id >= now));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Changes wait to be applied together, but for one in a folder not
    /// listed lately. One that has been swapped for another meanwhile is
    /// told from it; and the index isn't said to be as of what's waiting.
    #[test]
    fn swapped_while_waiting() {
        let d = scratch("swap");
        for f in ["dist/old", "next/new"] {
            std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            std::fs::write(d.join(f), "x").unwrap();
        }
        let root = d.as_os_str().as_bytes();
        let t = Told::new("swap", root, false);
        let started = Instant::now();
        t.tell(root, 5, 0, t.stream);
        assert!(t.comes(|l| l.event_id == 5) && started.elapsed() < BATCH / 2, "not seen yet: at once");
        std::fs::rename(d.join("dist"), d.join("dist.old")).unwrap();
        t.tell(root, 6, 0, t.stream);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::rename(d.join("next"), d.join("dist")).unwrap();
        t.tell(root, 7, 0, t.stream);
        assert_eq!(t.as_of(), 5, "seen: waiting for more");
        assert!(t.comes(|l| l.event_id == 7));
        let g = t.shared.live.read().unwrap();
        let mut held = Vec::new();
        crate::live::for_each_path(&g.as_ref().unwrap().to_listings(), b"/", |p, _| {
            held.extend(p.strip_prefix(root).filter(|r| !r.is_empty()).map(|r| String::from_utf8_lossy(r).into_owned()));
        });
        held.sort();
        assert_eq!(held, ["/dist", "/dist.old", "/dist.old/old", "/dist/new"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A big folder that's always changing is listed less while no one's
    /// searching, and as soon as someone does.
    #[test]
    fn quiet_pace() {
        let ms = Duration::from_millis;
        let (mut pace, now) = (Pace { quiet: true, ..Pace::default() }, Instant::now());
        pace.listed(b"/big", ms(400), ms(10), now);
        pace.listed(b"/huge", ms(500), ms(500), now);
        pace.listed(b"/small", ms(1), ms(1), now);
        let mut dirs: HashMap<_, _> = [&b"/big"[..], b"/huge", b"/small", b"/new"].map(|d| (d.to_vec(), (false, 7))).into();
        pace.sort(&mut dirs, now + ms(1500), false);
        let left = |dirs: &HashMap<Vec<u8>, _>| {
            let mut l: Vec<_> = dirs.keys().map(|d| String::from_utf8_lossy(d).into_owned()).collect();
            l.sort();
            l
        };
        assert_eq!(left(&dirs), ["/new", "/small"]);
        assert_eq!((pace.floor(), pace.wait(now)), (7, Some(ms(10_000) + BATCH)));
        // One comes free: with the batch that comes next.
        let mut dirs = HashMap::from([(b"/new".to_vec(), (false, 8))]);
        pace.sort(&mut dirs, now + ms(10_001), false);
        assert_eq!(left(&dirs), ["/big", "/new"]);
        assert_eq!(dirs[&b"/big"[..]], (false, 7));
        assert_eq!(pace.wait(now), Some(QUIET_MOST + BATCH));
        // A search: what's waiting, then the rest.
        pace.quiet = false;
        let mut dirs = HashMap::from([(b"/new".to_vec(), (false, 9))]);
        pace.sort(&mut dirs, now + ms(11_000), true);
        assert_eq!((left(&dirs), pace.floor(), pace.wait(now + ms(11_000))), (vec!["/new".into()], 7, Some(Duration::ZERO)));
        let mut dirs = HashMap::new();
        pace.sort(&mut dirs, now + ms(11_000), false);
        assert_eq!((left(&dirs), pace.floor(), pace.wait(now)), (vec!["/huge".into()], u64::MAX, None));
    }

    /// What's held back comes when it's asked for, and until then the index
    /// isn't said to be as of it.
    #[test]
    fn held_until_asked() {
        let d = scratch("held");
        // (Enough to take 4 ms to list, held for 4 seconds then.)
        for i in 0..10_000 {
            std::fs::write(d.join(format!("f{i}")), "").unwrap();
        }
        let root = d.as_os_str().as_bytes();
        let t = Told::new("held", root, false);
        t.tell(root, 5, 0, t.stream);
        assert!(t.comes(|l| l.event_id == 5));
        std::fs::write(d.join("new"), "x").unwrap();
        t.tell(root, 6, 0, t.stream);
        let new = crate::live::join(root, b"new");
        let look = || {
            let g = t.shared.live.read().unwrap();
            let l = g.as_ref().unwrap();
            (l.over.contains_key(&new), l.event_id)
        };
        std::thread::sleep(BATCH + Duration::from_millis(500));
        assert_eq!(look(), (false, 5));
        let asked = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| t.shared.catch_up(Duration::from_secs(5), false, true));
            // (It wakes the engine's own loop, which never starts here.)
            while !t.shared.hurry.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            t.tx.send(Vec::new()).unwrap();
        });
        assert_eq!(look(), (true, 6));
        assert!(asked.elapsed() < BATCH / 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Skip entries are folders however written: "/a/" is /a, and an empty
    /// one blocks nothing.
    #[test]
    fn skip_entries() {
        follower("skip", "/h");
        assert!(walk::blocked(b"/nonexistent-fsearch-skip/x") && !walk::blocked(b"/usr"));
    }
}
