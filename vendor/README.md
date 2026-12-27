# Vendored crates

## fsearch

[fsearch](https://github.com/noahdunnagan/fsearch) at rev
`88e63fdf850cf7749deae8198b187accd21f8ba5` (MIT, see `fsearch/LICENSE`),
used in place of the git dependency through `[patch]` in `Cargo.toml`.

Changes from upstream:

- `Engine::with_live` (`src/engine.rs`): read access to the live name
  index, which Finder2 adds folder sizes up from (`src/search.rs`,
  `Search::folder_sizes`).
- `frecency` and `git` (`src/frecency.rs`, `src/git.rs`) are modules of the
  library (`src/lib.rs`), not only of the `fsearch` binary (`src/main.rs`
  imports them from it; their `fsearch::query` paths are `crate::query`),
  for Finder2's git badges and Quick Open.
- `Cargo.toml`: its `[profile.*]` sections dropped (Cargo ignores them in a
  dependency, with a warning).
- `Part::of` (`src/query.rs`): a pattern with `?` or `[` and a character
  wider than a byte ("blár?", "파래요?") parses, where it panicked (it
  sliced one byte past every character, looking for a class's `]`).

- `apply_loop` (`src/engine.rs`): a replay that took over 2 s
  (`LONG_REPLAY`) is saved as soon as the live index has applied all of
  it. Upstream saves only after 50,000 changes or 12 hours in one run, so
  an app quit and started often (Finder2's dev builds) replayed the same
  growing history at every start (10 s by evening). Only the start's
  replay: not those of events dropped later on.
- `Engine::rebuild` and `Status::rebuilding` (`src/engine.rs`,
  `rebuild_all`): the owner crawls the whole disk afresh, as on the first
  run, and swaps that in, searches answering from the old index meanwhile
  (the apply loop waits, so what changes during the crawl is applied
  after); then the content index syncs all of home. For Finder2's
  Settings > Search, "Rebuild Index".
- `Listed` and `Engine::search_listed` (`src/engine.rs`), with
  `walk::scan_open` and `walk::list_open` (`src/walk.rs`): a name search
  in a folder the index doesn't hold (on another disk, or one skipped
  without Full Disk Access) lists that folder for it, as a first run's
  early index does, but into other volumes and skipped folders too, and
  without recording refusals in `DENIED`. Finder2 keeps a listing while
  someone types (`src/search.rs`, `Search::listed`).

- `apply_loop` (`src/engine.rs`): it folds the overlay into the base
  (a whole new index.bin) after 50,000 changes only if 20 minutes have
  passed since the last save (`COMPACT_GAP`), or at once past 400,000
  (`COMPACT_PENDING_MAX`): on a developer's Mac 50,000 came every 2 to 4
  minutes, each fold 2 s of CPU and ~280 MB written. Only what's added
  counts (`fold_due`): what's gone from the base is folded in for itself
  once it's an eighth of it (`COMPACT_DEAD_SHARE`), after 20 minutes too.
  And its thread runs at utility QoS (`utility_qos`).
- `apply_loop` (`src/engine.rs`): when a replay of dropped events has
  events dropped too, the next waits twice as long for quiet
  (`replay_quiet`), and every folder is checked for changes after five
  such replays (`REPLAYS_MAX`), not three: that's a minute of CPU with
  8 million entries.
- `apply_loop` too: `Live::event_id` (what the index is as of, and where
  the next start replays from) stays put while a replay's under way, whose
  events come in no order; only the stream that's on now says it's done;
  and checking every folder (`relist_changed`) moves it on only with no
  events on their way still. Upstream raised it with the first that came,
  so a save meanwhile lost what the replay had yet to bring.
- `try_upgrade` (`src/engine.rs`): a follower that takes over applies what
  the last owner's index lacked before it saves, not after; and once it
  follows a newer save, it no longer replays from a gap before that.
- `apply_loop` (`src/engine.rs`): changes are applied together every 2
  seconds (`BATCH`), not as each comes, but for 10 seconds after a search
  (`SEARCHING`). A search, a grep or `with_live` has those waiting applied
  first (`Shared::catch_up`, 20 ms at most; 250 for `with_live`), and
  `Engine::on_change` is told at once, before the index has them.
- `Live::diff` (`src/live.rs`): a folder is compared with the index once,
  in `fetch`, in name order. Upstream did it twice, the second time
  holding searches up, through a hash table with a copy of every name.
- `Pace` (`src/engine.rs`): while no one's searching, a folder may take a
  thousandth of the time being listed (`QUIET_SHARE`), not a fiftieth, but
  at least every 30 seconds. A search has those held back listed too, right
  after what's waiting (`Behind::held`); `with_live` waits for them.
- `Live::seen` (`src/live.rs`): the folders in each folder listed lately,
  by their inodes, so one swapped for another of the same name (a build
  moved into the last one's place) is told from it. Upstream had the old
  one's contents for good. In a folder not listed lately, one's taken to be
  swapped if it was renamed since the index was as of (`Within`,
  `src/walk.rs`), and a folder's name came or went beside it or it came
  from another folder; and that folder isn't kept waiting for more.
- `Engine::status` (`src/engine.rs`) never waits for the index: it's as it
  was last time while something writes to it.
- `Live::lay_out` (`src/live.rs`) and `Index::save_laid` (`src/index.rs`):
  a fold lays the new index out from the one in use, and writes it to the
  file a section at a time. Upstream copied all of it out as listings
  first, then built it in memory beside them (`Index::build`, still how a
  crawl's is made). The file is the same to the byte (`follows_the_disk`
  compares them).

- `Git::changed` (`src/git.rs`): a change in a repo gets its status read
  only if it was asked for (`Git::load`, recorded in `Repo::asked`), not
  when it was only looked up (`Git::repo`). Upstream read every repo ever
  looked up at its next change: Finder2's badges look up each repo shown,
  so a folder of 60 repos had all 60 read (git status and log each, 32 s
  in all) at the start's replay of what changed since the index's save.

- `parse_entry` (`src/walk.rs`): a file with more than one name (hard
  links: Rust's builds and pnpm's packages are full of them) has its size
  shared among them (`ATTR_FILE_LINKCOUNT`), so a folder holding them all
  adds up to the file once. Upstream gave each name the whole size: a
  Rust project's target folder of 8 GB added up to 35. An index saved
  before this (no `shares` file beside it, `SHARES` in `src/engine.rs`) is
  crawled again once, a minute after starting, in the background.

To move to a newer fsearch: copy its `src/`, `Cargo.toml`, `LICENSE` and
`README.md` here, apply the changes above again, and update the rev in
`Cargo.toml` and this file.

## accesskit_macos

[accesskit_macos](https://github.com/AccessKit/accesskit) 0.26.3 (MIT or
Apache-2.0, see `accesskit_macos/LICENSE-MIT` and `LICENSE.chromium`), used
by GPUI in place of the one on crates.io through `[patch]` in `Cargo.toml`.

Changes from upstream, all in `src/subclass.rs`:

- [AccessKit #835](https://github.com/AccessKit/accesskit/pull/835), which
  upstream has from 0.27.2 on: as a window closes, its content view keeps
  AccessKit's class if something observes the view. On Macs with a Touch Bar
  AppKit does, and putting the old class back removed its observer from
  under it: F2 crashed in `-[_NSTouchBarFinderObservation invalidate]`.
- A view that's observed before AccessKit gets to it keeps its class: its
  window works, but isn't read out by VoiceOver. #835 panics there, which in
  F2 would be a crash as a window opens (GPUI shows it first).

To be dropped once GPUI uses accesskit_macos 0.27.2 or newer
([zed-industries/gpui#163](https://github.com/zed-industries/gpui/issues/163)):
check first whether the panic can still happen then.
