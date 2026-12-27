//! What the sidebar shows that changes by itself: the disks mounted, the
//! cloud drives, and that search is getting ready. Looked at once a second
//! for every tab together, while one's open and a window can be seen, and
//! off the main thread: a server that's gone can hold up a look at its
//! volume for as long as it likes.

use std::ffi::CStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::*;

use super::home;
use crate::macos;
use crate::search::Search;

/// How often it looks; and how many looks apart search is asked once it's
/// ready (it stays so, but for something going very wrong).
const EVERY: Duration = Duration::from_secs(1);
const ONCE_READY: u32 = 30;

/// What there is to go to, less what Settings hide.
#[derive(Clone, Default, PartialEq, Debug)]
pub(super) struct Disks {
    pub icloud: bool,
    /// Mounted in /Volumes, and whether each can be ejected.
    pub volumes: Vec<(PathBuf, bool)>,
    /// Cloud drives' folders (Dropbox's, Google Drive's...).
    pub cloud: Vec<PathBuf>,
}

/// What tells that `Disks` changed, cheaply: the system's own list of what's
/// mounted, which it gives without asking the disks.
#[derive(PartialEq)]
struct Signs {
    mounted: Vec<PathBuf>,
    icloud: bool,
    cloud: Vec<PathBuf>,
}

impl Signs {
    fn now() -> Signs {
        let mut cloud: Vec<PathBuf> =
            std::fs::read_dir(home().join("Library/CloudStorage")).into_iter().flatten().flatten().map(|e| e.path()).collect();
        cloud.sort();
        // (iCloud Drive's parent, not the folder: that's consent-gated, so
        // even a stat can raise a privacy prompt.)
        Signs { mounted: mounted(), icloud: home().join("Library/Mobile Documents").exists(), cloud }
    }
}

/// Where volumes are mounted in /Volumes.
fn mounted() -> Vec<PathBuf> {
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    // (Room for those mounted just now.)
    let mut stats: Vec<libc::statfs> = Vec::with_capacity(count.max(0) as usize + 8);
    let size = stats.capacity() * std::mem::size_of::<libc::statfs>();
    let count = unsafe { libc::getfsstat(stats.as_mut_ptr(), size as i32, libc::MNT_NOWAIT) };
    unsafe { stats.set_len(count.max(0) as usize) };
    let at = |s: &libc::statfs| PathBuf::from(std::ffi::OsStr::from_bytes(unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) }.to_bytes()));
    let mut mounted: Vec<PathBuf> = stats.iter().map(at).filter(|p| p.parent() == Some(Path::new("/Volumes"))).collect();
    mounted.sort();
    mounted
}

/// The volumes: the startup disk is in /Volumes too, as a link to /; and a
/// folder left there isn't a volume.
fn volumes() -> Vec<(PathBuf, bool)> {
    let real = |v: &std::fs::DirEntry| v.file_type().is_ok_and(|t| !t.is_symlink());
    std::fs::read_dir("/Volumes")
        .into_iter()
        .flatten()
        .flatten()
        .filter(real)
        .filter_map(|volume| {
            let (mounted, ejectable) = macos::volume_flags(&volume.path());
            mounted.then(|| (volume.path(), ejectable))
        })
        .collect()
}

pub(super) struct Around {
    pub disks: Disks,
    /// "Getting search ready…", while it is. (Only then: how many files it
    /// knows is nothing to most people.)
    pub search: SharedString,
    engine: Option<Arc<Search>>,
    watch: Task<()>,
}

/// The one every tab looks at; and what was there when it last looked, for
/// the next window to start with.
struct Shared(WeakEntity<Around>, Disks);

impl Global for Shared {}

impl Around {
    /// The one there is, or a new one looking from now on (till the last tab
    /// with it is closed).
    pub(super) fn shared(engine: &Option<Arc<Search>>, cx: &mut App) -> Entity<Around> {
        if let Some(around) = cx.try_global::<Shared>().and_then(|s| s.0.upgrade()) {
            return around;
        }
        let last = cx.try_global::<Shared>().map(|s| s.1.clone());
        let disks = last.unwrap_or_else(|| {
            let signs = Signs::now();
            Disks { icloud: signs.icloud, volumes: Vec::new(), cloud: signs.cloud }
        });
        let around = cx.new(|cx| {
            let search = if engine.is_none() { "fsearch unavailable".into() } else { SharedString::default() };
            let mut around = Around { disks: disks.clone(), search, engine: engine.clone(), watch: Task::ready(()) };
            around.look(cx);
            around
        });
        cx.set_global(Shared(around.downgrade(), disks));
        around
    }

    /// Look now (something was just ejected), then every so often.
    pub(super) fn look(&mut self, cx: &mut Context<Self>) {
        self.watch = cx.spawn(async move |this, cx| {
            let mut signs = None;
            // (Till search is asked again.)
            let mut asked_in = 0;
            loop {
                let Ok(engine) = this.update(cx, |this, _| this.engine.clone().filter(|_| asked_in == 0)) else { break };
                let looked = cx.background_executor().spawn(async move {
                    let ready = engine.map(|e| e.ready());
                    let now = Signs::now();
                    let disks = (signs.as_ref() != Some(&now)).then(|| Disks { icloud: now.icloud, volumes: volumes(), cloud: now.cloud.clone() });
                    (now, disks, ready)
                });
                let (now, disks, ready) = looked.await;
                signs = Some(now);
                asked_in = match ready {
                    Some(true) => ONCE_READY,
                    _ => asked_in.saturating_sub(1),
                };
                if this.update(cx, |this, cx| this.found(disks, ready, cx)).is_err() {
                    break;
                }
                // (No window in sight: nobody's looking.)
                loop {
                    cx.background_executor().timer(EVERY).await;
                    let seen = this.update(cx, |_, cx| {
                        cx.windows().into_iter().any(|w| w.update(cx, |_, window, _| window.is_visible()).unwrap_or(false))
                    });
                    match seen {
                        Ok(false) => {}
                        Ok(true) => break,
                        Err(_) => return,
                    }
                }
            }
        });
    }

    fn found(&mut self, disks: Option<Disks>, ready: Option<bool>, cx: &mut Context<Self>) {
        if let Some(disks) = disks.filter(|d| *d != self.disks) {
            cx.global_mut::<Shared>().1 = disks.clone();
            self.disks = disks;
            cx.notify();
        }
        if let Some(ready) = ready {
            let status: SharedString = if ready { "".into() } else { "Getting search ready…".into() };
            if status != self.search {
                self.search = status;
                cx.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// What the sidebar shows is on the system's list, so one coming or
    /// going is noticed.
    #[test]
    fn volumes_are_on_the_systems_list() {
        let mounted = super::mounted();
        for (volume, _) in super::volumes() {
            assert!(mounted.contains(&volume), "{volume:?}");
        }
    }
}
