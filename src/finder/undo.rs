//! Undo and redo for file operations, as Finder has them. Each operation is
//! kept as what it did on disk (items moved, the Trash included, and items
//! made); undoing it does the opposite, and what that did is in turn what
//! redo undoes.
//!
//! Undo, redo, Put Back and Delete Immediately do their file work off the
//! main thread, one at a time for each tab and in the order they're asked
//! (`in_turn`): a second ⌘Z waits for the first.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use gpui::*;

use super::Finder;
use super::menu::parents;
use super::places::{self, Virtual};
use crate::listing::count;
use crate::{fileops, macos};

/// How many operations back undo reaches.
const DEPTH: usize = 100;

#[derive(Default)]
pub(super) struct Op {
    /// Moved or renamed (into the Trash included): (from, to).
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Made: new folders, copies, archives, aliases.
    pub created: Vec<PathBuf>,
}

impl Op {
    pub(super) fn moved(moved: Vec<(PathBuf, PathBuf)>) -> Op {
        Op { moved, created: Vec::new() }
    }

    pub(super) fn created(created: Vec<PathBuf>) -> Op {
        Op { moved: Vec::new(), created }
    }

    /// Where it left things, to show and select them.
    pub(super) fn results(&self) -> Vec<PathBuf> {
        self.moved.iter().map(|(_, to)| to.clone()).chain(self.created.iter().cloned()).collect()
    }

    /// The folders whose listing it changes: where things were and are.
    fn folders(&self) -> Vec<PathBuf> {
        parents(self.moved.iter().flat_map(|(from, to)| [from, to]).chain(&self.created).cloned())
    }

    fn is_empty(&self) -> bool {
        self.moved.is_empty() && self.created.is_empty()
    }

    /// Do the opposite: put what was made in the Trash, then move things
    /// back, last first (so what a copy replaced comes back once the copy
    /// is out of its way). Returns what that did, and what stopped it part
    /// way, if something did.
    pub(super) fn revert(self) -> (Op, Option<io::Error>) {
        let mut done = Op::default();
        let stopped = self.revert_into(&mut done).err();
        (done, stopped)
    }

    fn revert_into(self, done: &mut Op) -> io::Result<()> {
        // (A folder made to hold what was moved, New Folder with Selection's
        // or Tidy Up's, goes once they're out of it, and only if it's empty
        // then: not before, with them inside.)
        let (holders, made): (Vec<PathBuf>, Vec<PathBuf>) =
            self.created.into_iter().partition(|c| self.moved.iter().any(|(_, to)| to.starts_with(c)));
        for path in made {
            let trashed = macos::trash(&path).map_err(io::Error::other)?;
            done.moved.push((path, trashed));
        }
        for (from, to) in self.moved.into_iter().rev() {
            if from.symlink_metadata().is_ok() {
                let name = from.file_name().unwrap_or_default().to_string_lossy();
                return Err(io::Error::other(format!("Can't undo: “{name}” is back in its place already.")));
            }
            fileops::move_item(&to, &from)?;
            done.moved.push((to, from));
        }
        for path in holders {
            if std::fs::read_dir(&path).is_ok_and(|mut d| d.all(|e| e.is_ok_and(|e| e.file_name() == ".DS_Store"))) {
                let trashed = macos::trash(&path).map_err(io::Error::other)?;
                done.moved.push((path, trashed));
            }
        }
        Ok(())
    }
}

/// `revert`, and what went (back) to the Trash can be put back again.
fn revert_remembering(op: Op) -> (Op, Option<io::Error>) {
    let (done, stopped) = op.revert();
    let trashed: Vec<_> = done.moved.iter().filter(|(_, to)| places::is_trashed(to)).cloned().collect();
    places::remember_trashed(&trashed);
    (done, stopped)
}

/// Undo what was done outside a window (a Folder Rule's, src/rules.rs) as
/// ⌘Z does: what was made put in the Trash, what was moved put back (from
/// the Trash too).
pub(crate) fn revert_outside(moved: Vec<(PathBuf, PathBuf)>, created: Vec<PathBuf>) -> io::Result<()> {
    revert_remembering(Op { moved, created }).1.map_or(Ok(()), Err)
}

/// Something done in its turn (see `in_turn`).
pub(super) enum Step {
    Undo,
    Redo,
    /// Out of the Trash, back where they were.
    PutBack(Vec<PathBuf>),
    /// For good.
    Delete(Vec<PathBuf>),
    /// An operation done meanwhile, to remember.
    Record(Op),
}

/// A step's file work, for a background thread.
enum Work {
    Revert { op: Op, redo: bool },
    PutBack(Vec<PathBuf>),
    Delete(Vec<PathBuf>),
}

/// What a step's work did.
struct Did {
    kind: DidKind,
    /// What it moved.
    op: Op,
    /// What went wrong (the last of it).
    failed: Option<String>,
    /// The folders whose listing it changes.
    folders: Vec<PathBuf>,
    /// Those that were to go and are still there.
    stayed: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum DidKind {
    Undone,
    Redone,
    PutBack,
    Deleted,
}

impl Work {
    fn run(self) -> Did {
        match self {
            Work::Revert { op, redo } => {
                let folders = op.folders();
                let (op, stopped) = revert_remembering(op);
                let kind = if redo { DidKind::Redone } else { DidKind::Undone };
                Did { kind, op, failed: stopped.map(|e| e.to_string()), folders, stayed: Vec::new() }
            }
            Work::PutBack(paths) => {
                let (moved, failed) = places::put_back_all(&paths);
                let gone: HashSet<&PathBuf> = moved.iter().map(|(from, _)| from).collect();
                let stayed = paths.into_iter().filter(|p| !gone.contains(p)).collect();
                let op = Op::moved(moved);
                Did { kind: DidKind::PutBack, folders: op.folders(), op, failed, stayed }
            }
            Work::Delete(paths) => {
                let failed = places::delete_all(&paths);
                let folders = parents(paths.iter().cloned());
                // (What couldn't be deleted can still be put back.)
                let (stayed, gone): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| p.symlink_metadata().is_ok());
                places::forget_trashed(&gone);
                Did { kind: DidKind::Deleted, op: Op::default(), failed, folders, stayed }
            }
        }
    }

    /// What it's doing, said if it takes a while.
    fn label(&self) -> String {
        let what = |paths: &[PathBuf]| match paths {
            [one] => format!("“{}”", one.file_name().unwrap_or_default().to_string_lossy()),
            many => count(many.len(), "item"),
        };
        match self {
            Work::Revert { redo: false, .. } => "Undoing…".into(),
            Work::Revert { redo: true, .. } => "Redoing…".into(),
            Work::PutBack(paths) => format!("Putting back {}", what(paths)),
            Work::Delete(paths) => format!("Deleting {}", what(paths)),
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    undo: Vec<Op>,
    redo: Vec<Op>,
    /// A step's under way, and those asked since, in order.
    busy: bool,
    waiting: VecDeque<Step>,
}

impl History {
    /// An operation done (a new one forgets what was undone). While a step's
    /// under way, after it: undone just before this, it isn't what redo does
    /// next; redone, it's what was done before it.
    fn record(&mut self, op: Op) {
        if op.is_empty() {
            return;
        }
        if self.busy {
            return self.waiting.push_back(Step::Record(op));
        }
        self.redo.clear();
        self.remember(op);
    }

    fn remember(&mut self, op: Op) {
        self.undo.push(op);
        if self.undo.len() > DEPTH {
            self.undo.remove(0);
        }
    }

    /// Have `step` done in its turn. Whether nothing's under way: `next` is
    /// to be started on.
    fn ask(&mut self, step: Step) -> bool {
        self.waiting.push_back(step);
        !std::mem::replace(&mut self.busy, true)
    }

    /// The next step's work (None: nothing more asked, none's under way).
    fn next(&mut self) -> Option<Work> {
        while let Some(step) = self.waiting.pop_front() {
            match step {
                Step::Undo | Step::Redo => {
                    let redo = matches!(step, Step::Redo);
                    if let Some(op) = if redo { self.redo.pop() } else { self.undo.pop() } {
                        return Some(Work::Revert { op, redo });
                    }
                }
                Step::PutBack(paths) => return Some(Work::PutBack(paths)),
                Step::Delete(paths) => return Some(Work::Delete(paths)),
                Step::Record(op) => {
                    self.redo.clear();
                    self.remember(op);
                }
            }
        }
        self.busy = false;
        None
    }

    /// Keep what a step did: undone, for redo; redone or put back, for undo.
    /// Stopped part way, that's as far as it got.
    fn did(&mut self, kind: DidKind, op: Op) {
        if op.is_empty() {
            return;
        }
        match kind {
            DidKind::Undone => self.redo.push(op),
            DidKind::Redone => self.remember(op),
            DidKind::PutBack => {
                self.redo.clear();
                self.remember(op);
            }
            DidKind::Deleted => {}
        }
    }
}

impl Finder {
    /// Remember an operation for undo (a new one forgets what was undone).
    pub(super) fn record(&mut self, op: Op) {
        self.history.borrow_mut().record(op);
    }

    /// ⌘Z, or with `redo` ⇧⌘Z: then show where things are now.
    pub(super) fn undo(&mut self, redo: bool, cx: &mut Context<Self>) {
        self.in_turn(if redo { Step::Redo } else { Step::Undo }, cx);
    }

    /// Do `step` off the main thread, once what was asked before it is done:
    /// each of them acts on what the last one left. (The tab closed
    /// meanwhile, they're all still done.)
    pub(super) fn in_turn(&mut self, step: Step, cx: &mut Context<Self>) {
        // (Gone from view at once, and nothing more done to them.)
        let going = match &step {
            Step::PutBack(paths) | Step::Delete(paths) => paths.clone(),
            _ => Vec::new(),
        };
        self.leave(&going, cx);
        if !self.history.borrow_mut().ask(step) {
            return;
        }
        let history = Rc::clone(&self.history);
        cx.spawn(async move |this, cx| {
            loop {
                let next = history.borrow_mut().next();
                let Some(work) = next else { break };
                let label = work.label();
                let job = this.update(cx, |this, cx| this.start_job(label, None, cx)).ok();
                // (What fades out isn't cut short by its folder listed again.)
                let faded = matches!(work, Work::PutBack(_) | Work::Delete(_)).then(|| cx.background_executor().timer(super::motion::LEAVE));
                let Did { kind, op, failed, folders, stayed } = cx.background_executor().spawn(async move { work.run() }).await;
                if let Some(faded) = faded {
                    faded.await;
                }
                // (What came back is shown, and fades in.)
                let back = if matches!(kind, DidKind::Undone | DidKind::Redone) { op.results() } else { Vec::new() };
                history.borrow_mut().did(kind, op);
                this.update(cx, |this, cx| {
                    this.jobs.retain(|j| Some(j.id) != job);
                    this.motions.stayed(stayed);
                    if !back.is_empty() {
                        this.arrive(&back, cx);
                        this.select_when_listed(back);
                    }
                    if let Some(e) = failed {
                        this.show_notice(e, cx);
                    }
                    this.reload_folders(&folders, cx);
                    // (The Trash's items are found again from nothing: what's
                    // in it then is shown, put back and trashed again too.)
                    if this.virtual_folder == Some(Virtual::Trash) && !this.searching {
                        this.motions.listed();
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Something that takes a while, shown under the files if it does. Its
    /// number, to take it out by.
    pub(super) fn start_job(&mut self, label: String, progress: Option<std::sync::Arc<fileops::Progress>>, cx: &mut Context<Self>) -> usize {
        self.next_job += 1;
        self.jobs.push(super::transfer::Job { id: self.next_job, label: label.into(), progress, started: Instant::now() });
        self.tick_jobs(cx);
        self.next_job
    }
}

/// The order things are undone in; and undo and redo on a disk image, whose
/// Trash is its own: what a copy made goes to the Trash and comes back, what
/// was replaced comes back, a move goes back; and nothing's put back over
/// something new in its place.
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{DidKind, History, Op, Step, Work};
    use crate::fileops::safety::Disk;
    use crate::fileops::{self, How, Progress, Resolve};

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    /// What putting `src` into `dir` did, as Undo keeps it.
    fn put(src: &Path, dir: &Path, how: How, resolve: Resolve) -> Op {
        let plan: Vec<_> = fileops::plan(&[src.to_path_buf()], dir, how).unwrap().into_iter().map(|i| (i, resolve)).collect();
        let (done, error) = fileops::execute(&plan, &Progress::default());
        assert!(error.is_none(), "{error:?}");
        Op { moved: done.moved, created: done.created }
    }

    /// Undone, all of it.
    fn undone(op: Op) -> Op {
        let (done, stopped) = op.revert();
        assert!(stopped.is_none(), "{stopped:?}");
        done
    }

    #[test]
    #[ignore = "mounts disk images: cargo test safety -- --ignored"]
    fn safety_undo_and_redo_a_copy() {
        let disk = Disk::new("undo-copy", 64, "APFS");
        let src = disk.root.join("In/letter.txt");
        write(&src, "dear");
        let copy = disk.root.join("Out/letter.txt");
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        let back = undone(put(&src, &disk.root.join("Out"), How::Copy, Resolve::KeepBoth));
        assert!(!copy.exists(), "the copy gone");
        let (_, trashed) = &back.moved[0];
        assert!(trashed.starts_with(disk.trash()) && read(trashed).as_deref() == Some("dear"), "to this disk's Trash: {trashed:?}");
        assert_eq!(read(&src).as_deref(), Some("dear"), "the original untouched");
        undone(back);
        assert_eq!(read(&copy).as_deref(), Some("dear"), "redone: back from the Trash");
    }

    #[test]
    #[ignore = "mounts disk images: cargo test safety -- --ignored"]
    fn safety_undo_a_replace_brings_back_what_was_replaced() {
        let disk = Disk::new("undo-replace", 64, "APFS");
        let (src, there) = (disk.root.join("In/plan.txt"), disk.root.join("Out/plan.txt"));
        write(&src, "new");
        write(&there, "old");
        let op = put(&src, &disk.root.join("Out"), How::Copy, Resolve::Replace);
        assert_eq!(read(&there).as_deref(), Some("new"));
        let back = undone(op);
        assert_eq!(read(&there).as_deref(), Some("old"), "the replaced one back");
        assert!(back.moved.iter().any(|(_, to)| to.starts_with(disk.trash()) && read(to).as_deref() == Some("new")), "the copy in the Trash, not lost");
        assert_eq!(read(&src).as_deref(), Some("new"));
    }

    #[test]
    #[ignore = "mounts disk images: cargo test safety -- --ignored"]
    fn safety_undo_a_move_and_not_over_something_new() {
        let disk = Disk::new("undo-move", 64, "APFS");
        let src = disk.root.join("In/photo.jpg");
        write(&src, "pixels");
        std::fs::create_dir_all(disk.root.join("Out")).unwrap();
        let op = put(&src, &disk.root.join("Out"), How::Move, Resolve::KeepBoth);
        let moved_to = disk.root.join("Out/photo.jpg");
        assert!(!src.exists() && moved_to.exists());
        undone(op);
        assert_eq!(read(&src).as_deref(), Some("pixels"), "moved back");
        // Moved again, and something new put where it was: undo stops
        // rather than put it back over that.
        let op = put(&src, &disk.root.join("Out"), How::Move, Resolve::KeepBoth);
        write(&src, "something new");
        let (done, refused) = op.revert();
        assert!(refused.is_some() && done.moved.is_empty(), "refused");
        assert_eq!(read(&src).as_deref(), Some("something new"), "not overwritten");
        assert_eq!(read(&moved_to).as_deref(), Some("pixels"), "and the moved one where it is");
    }

    /// A folder of its own in the temporary one, gone after.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("f2-undo-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        /// `names` moved from In to Out, as Undo keeps it.
        fn moved(&self, names: &[&str]) -> Op {
            let pairs: Vec<_> = names.iter().map(|n| (self.0.join("In").join(n), self.0.join("Out").join(n))).collect();
            for (from, to) in &pairs {
                write(from, "it");
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::rename(from, to).unwrap();
            }
            Op::moved(pairs)
        }

        fn has(&self, at: &str) -> bool {
            self.0.join(at).exists()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The next step done and kept, as `in_turn` does it. (Nothing here goes
    /// to the Trash.) Why it stopped, if it did.
    fn step(history: &mut History) -> Option<String> {
        let Some(work @ Work::Revert { .. }) = history.next() else { panic!("nothing to do") };
        let did = work.run();
        history.did(did.kind, did.op);
        did.failed
    }

    #[test]
    fn undone_one_at_a_time_in_order() {
        let dir = Scratch::new("order");
        let mut history = History::default();
        history.record(dir.moved(&["first"]));
        history.record(dir.moved(&["second"]));
        // ⌘Z, and twice more while it's under way: one runs, the others wait.
        assert!(history.ask(Step::Undo), "nothing's under way: started");
        let Some(Work::Revert { op, .. }) = history.next() else { panic!() };
        assert!(op.moved[0].0.ends_with("second"), "the last one first");
        assert!(!history.ask(Step::Undo) && !history.ask(Step::Undo), "after it, not beside it");
        let (op, _) = op.revert();
        history.did(DidKind::Undone, op);
        assert!(dir.has("In/second") && dir.has("Out/first"));
        step(&mut history);
        assert!(dir.has("In/first"));
        assert!(history.next().is_none(), "nothing left for the third");
        // And ⇧⌘Z twice: both again, in the order they were first done.
        assert!(history.ask(Step::Redo) && !history.ask(Step::Redo));
        step(&mut history);
        assert!(dir.has("Out/first") && dir.has("In/second"));
        step(&mut history);
        assert!(dir.has("Out/second") && history.next().is_none());
        assert_eq!((history.undo.len(), history.redo.len()), (2, 0));
    }

    /// Something else done (a copy's end, a rename) while one's undone, or
    /// redone: it's the last thing done, and there's nothing to redo.
    #[test]
    fn recorded_meanwhile() {
        let dir = Scratch::new("meanwhile");
        for redo in [false, true] {
            let mut history = History::default();
            history.record(dir.moved(&["old"]));
            if redo {
                history.ask(Step::Undo);
                step(&mut history);
                assert!(history.next().is_none());
            }
            history.ask(if redo { Step::Redo } else { Step::Undo });
            let Some(Work::Revert { op, .. }) = history.next() else { panic!() };
            let (op, _) = op.revert();
            history.record(dir.moved(&["new"]));
            history.did(if redo { DidKind::Redone } else { DidKind::Undone }, op);
            assert!(history.next().is_none());
            assert!(history.redo.is_empty());
            let names: Vec<_> = history.undo.iter().map(|o| o.moved[0].1.file_name().unwrap().to_owned()).collect();
            assert_eq!(names, if redo { vec!["old", "new"] } else { vec!["new"] });
        }
    }

    /// Stopped part way: what it did is what redo does back, and nothing's
    /// put over what's new.
    #[test]
    fn stopped_part_way() {
        let dir = Scratch::new("part-way");
        let mut history = History::default();
        history.record(dir.moved(&["earlier"]));
        history.record(dir.moved(&["a", "b", "c"]));
        write(&dir.0.join("In/b"), "new");
        history.ask(Step::Undo);
        let why = step(&mut history).expect("stopped");
        assert!(why.contains("“b” is back in its place already"), "{why}");
        assert!(dir.has("In/c") && dir.has("Out/b") && dir.has("Out/a"), "the last one back, the others where they were");
        assert_eq!(read(&dir.0.join("In/b")).as_deref(), Some("new"));
        assert!(history.next().is_none());
        // Redo moves again what was moved back, no more; and ⌘Z goes on to
        // that, then to what was done earlier.
        history.ask(Step::Redo);
        assert_eq!(step(&mut history), None);
        assert!(dir.has("Out/c") && !dir.has("In/c"));
        history.ask(Step::Undo);
        history.ask(Step::Undo);
        step(&mut history);
        assert!(dir.has("In/c") && dir.has("Out/a"));
        step(&mut history);
        assert!(dir.has("In/earlier"));
    }

    /// Put Back is done in its turn too, then undone; and deleting keeps
    /// nothing to undo.
    #[test]
    fn put_back_and_delete_in_turn() {
        let dir = Scratch::new("in-turn");
        let mut history = History::default();
        history.record(dir.moved(&["old"]));
        assert!(history.ask(Step::PutBack(vec![dir.0.join("Out/x")])));
        history.ask(Step::Undo);
        history.ask(Step::Delete(vec![dir.0.join("Out/y")]));
        history.ask(Step::Undo);
        assert!(matches!(history.next(), Some(Work::PutBack(_))));
        history.did(DidKind::PutBack, dir.moved(&["x"]));
        step(&mut history);
        assert!(dir.has("In/x") && dir.has("Out/old"), "⌘Z undid the Put Back asked before it");
        write(&dir.0.join("Out/y"), "it");
        let Some(work @ Work::Delete(_)) = history.next() else { panic!() };
        assert_eq!(work.label(), "Deleting “y”");
        let Work::Delete(paths) = work else { unreachable!() };
        assert_eq!(super::places::delete_all(&paths), None);
        assert!(!dir.has("Out/y"));
        history.did(DidKind::Deleted, Op::default());
        step(&mut history);
        assert!(dir.has("In/old") && history.next().is_none());
    }
}
