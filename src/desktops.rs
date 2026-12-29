//! Switching desktops (Spaces) at once, without macOS's slide: one before,
//! one after, or straight to the first, second… (see desktops.m for how).
//! Shortcuts to them are Settings' `shortcuts`, as any command's
//! ("desktop:next", "desktop:3"). Given the keys macOS has for the same
//! (⌃→, ⌃3), macOS's own are off while F2's open.
//!
//! In beta. It takes Accessibility, as anything pressing keys does.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use gpui::{App, BorrowAppContext as _};

use crate::macos;
use crate::settings::Settings;

/// As many as have a shortcut of their own (⌃1 to ⌃9).
pub const MOST: usize = 9;

/// macOS's shortcuts to them, by its ids: the one before, the one after,
/// and the first to the sixteenth. First, ⌘Tab and ⇧⌘Tab, held the same way
/// (see `switcher`).
const MACOS: [i32; 20] = [1, 2, 79, 81, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Go {
    Previous,
    Next,
    /// The first (1), second…
    To(usize),
}

impl Go {
    /// Every one there's a shortcut for, with `desktops` of them.
    pub fn all(desktops: usize) -> impl Iterator<Item = Go> {
        [Go::Previous, Go::Next].into_iter().chain((1..=desktops.min(MOST)).map(Go::To))
    }

    /// What Settings keep its shortcut by.
    pub fn key(self) -> String {
        match self {
            Go::Previous => "desktop:previous".into(),
            Go::Next => "desktop:next".into(),
            Go::To(n) => format!("desktop:{n}"),
        }
    }

    pub fn by_key(key: &str) -> Option<Go> {
        match key.strip_prefix("desktop:")? {
            "previous" => Some(Go::Previous),
            "next" => Some(Go::Next),
            n => n.parse().ok().filter(|n| (1..=MOST).contains(n)).map(Go::To),
        }
    }

    pub fn title(self) -> String {
        match self {
            Go::Previous => "Previous Desktop".into(),
            Go::Next => "Next Desktop".into(),
            Go::To(n) => format!("Desktop {n}"),
        }
    }

    /// Its symbol, and the words Quick Open finds it by.
    pub fn about(self) -> (&'static str, &'static str) {
        match self {
            Go::Previous => ("arrow.left.to.line", "previous desktop space workspace left switch go"),
            Go::Next => ("arrow.right.to.line", "next desktop space workspace right switch go"),
            Go::To(_) => ("menubar.dock.rectangle", "desktop space workspace switch go"),
        }
    }

    /// macOS's own keys for it.
    pub fn macos_keys(self) -> String {
        match self {
            Go::Previous => "ctrl-left".into(),
            Go::Next => "ctrl-right".into(),
            Go::To(n) => format!("ctrl-{n}"),
        }
    }
}

/// Which of a display's desktops `go` is, from the one at `from`: None at
/// either end, or if there's none such. `kinds` are as Mission Control has
/// them, first to last: 0 a desktop, else an app in full screen. (The one
/// before and after may be either; "Desktop 2" is the second that's a
/// desktop, as macOS counts.)
fn target(go: Go, kinds: &[i32], from: usize) -> Option<usize> {
    match go {
        Go::Previous => from.checked_sub(1),
        Go::Next => Some(from + 1).filter(|&to| to < kinds.len()),
        Go::To(n) => kinds.iter().enumerate().filter(|(_, kind)| **kind == 0).nth(n.checked_sub(1)?).map(|(i, _)| i),
    }
}

/// Where the last one asked for went: which display, to which desktop.
struct Went {
    display: u64,
    to: usize,
    at: Instant,
}

static WENT: Mutex<Option<Went>> = Mutex::new(None);

/// For so long after a switch, where it's going is where we are: macOS may
/// still say an earlier one, and counted from that, the next would go too
/// far (past the last, where the Dock can hang). (It takes about 35 ms.
/// Longer, and we'd miss that you'd swiped somewhere else since.)
const SETTLES: Duration = Duration::from_millis(500);
/// And after so long, it should have (macOS's own slide takes 1.2 s).
const LOOKS: Duration = Duration::from_millis(1000);

/// Beta features are on (and it hasn't stopped working).
static AVAILABLE: AtomicBool = AtomicBool::new(false);
/// How many times in a row macOS hasn't switched. At `ENOUGH`, F2 lets go of
/// the keys, so macOS's own work again: an update can break this.
static FAILED: AtomicU32 = AtomicU32::new(0);
const ENOUGH: u32 = 3;

/// Whether it's there to have.
pub fn available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

/// Whether it is with `settings`: for what's set from them (this may hear
/// of a change after the rest does).
pub fn on(settings: &Settings) -> bool {
    settings.beta && FAILED.load(Ordering::Relaxed) < ENOUGH
}

/// How many desktops there are here (apps in full screen aside).
pub fn count() -> usize {
    macos::desktops().map_or(0, |d| d.kinds.iter().filter(|k| **k == 0).count())
}

pub fn init(cx: &mut App) {
    apply(cx);
    cx.observe_global::<Settings>(apply).detach();
}

fn apply(cx: &mut App) {
    let settings = Settings::get(cx);
    AVAILABLE.store(on(settings), Ordering::Relaxed);
    let mut keys = Vec::new();
    if on(settings) {
        keys.extend(settings.shortcuts.iter().filter(|(what, _)| Go::by_key(what).is_some()).filter_map(|(_, s)| crate::hotkeys::parse(s)));
    }
    if crate::switcher::on_cmd_tab(settings) {
        keys.extend([crate::switcher::CMD_TAB, crate::switcher::BACK].into_iter().filter_map(crate::hotkeys::parse));
    }
    *KEYS.lock().unwrap() = keys;
    hold(false);
}

/// The keys F2's have (a key code, and Carbon's modifiers).
static KEYS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
/// macOS's shortcuts turned off for them, and the keys each has.
static HELD: Mutex<Option<HashMap<i32, (u32, u32)>>> = Mutex::new(None);

/// Turn macOS's own off where F2 has the same keys, and those it no longer
/// has on again. `every`: all of them (while one's recorded in Settings:
/// pressed, macOS would switch, and we'd never see it).
fn hold(every: bool) {
    let keys = KEYS.lock().unwrap();
    let mut held = HELD.lock().unwrap();
    let held = held.get_or_insert_with(HashMap::new);
    for id in MACOS {
        match held.get(&id) {
            Some(key) if !every && !keys.contains(key) => {
                macos::macos_key_set(id, true);
                held.remove(&id);
            }
            Some(_) => {}
            None => {
                // (⌘Tab isn't a desktop's.)
                if let Some(key) = macos::macos_key(id).filter(|key| every && id > 2 || keys.contains(key)) {
                    macos::macos_key_set(id, false);
                    held.insert(id, key);
                }
            }
        }
    }
}

/// A shortcut's being recorded, or no longer.
pub fn recording(what: Option<&str>) {
    if available() {
        hold(what.is_some_and(|what| Go::by_key(what).is_some()));
    }
}

/// Where we are, or are on our way to.
fn from(went: &Option<Went>, now: &macos::Desktops) -> usize {
    went.as_ref().filter(|w| w.display == now.display && w.at.elapsed() < SETTLES && w.to < now.kinds.len()).map_or(now.at, |w| w.to)
}

/// Off to `to`: when it was asked for, or None if it couldn't be.
fn swipe(went: &mut Option<Went>, display: u64, from: usize, to: usize) -> Option<Instant> {
    let asked = Instant::now();
    if !macos::desktop_swipe(to > from, to.abs_diff(from)) {
        eprintln!("desktops: the swipe couldn't be made");
        return None;
    }
    *went = Some(Went { display, to, at: asked });
    Some(asked)
}

/// To the desktop a window's on (by its number), and wait till we're there:
/// it's then brought forward with nothing left to slide. If we don't get
/// there, or it's on another display's, macOS slides to it as it always has.
/// Not on the main thread.
pub fn to_window(id: u32) {
    let (Some(now), Some(to)) = (macos::desktops(), macos::window_desktop(id)) else { return };
    let mut went = WENT.lock().unwrap();
    let from = from(&went, &now);
    if to == from && to == now.at || to >= now.kinds.len() {
        return;
    }
    if to != from && swipe(&mut went, now.display, from, to).is_none() {
        return;
    }
    drop(went);
    let asked = Instant::now();
    while asked.elapsed() < SETTLES {
        if macos::desktops().is_some_and(|d| d.at == to) {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    eprintln!("desktops: asked for {} for a window, and macOS hasn't gone there", to + 1);
}

/// What Mission Control calls the desktop a window's on: "Desktop 2", or
/// "Full Screen" for an app in full screen. None if it's on another
/// display's, or macOS won't say. Not on the main thread.
pub fn name_of(id: u32) -> Option<String> {
    called(&macos::desktops()?.kinds, macos::window_desktop(id)?)
}

/// (Of `kinds`, as `target` has them, the one at `at`.)
fn called(kinds: &[i32], at: usize) -> Option<String> {
    Some(match kinds.get(at)? {
        0 => format!("Desktop {}", kinds[..=at].iter().filter(|kind| **kind == 0).count()),
        _ => "Full Screen".into(),
    })
}

/// Go to a desktop, on the display the pointer's on.
pub fn go(go: Go, cx: &mut App) {
    if !macos::accessibility(false) {
        macos::accessibility(true);
        crate::shots::note(
            "Desktops Need Accessibility".into(),
            format!("Allow {} in System Settings > Privacy & Security > Accessibility to switch desktops.", crate::APP_NAME),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"),
            cx,
        );
        return;
    }
    let Some(now) = macos::desktops() else {
        eprintln!("desktops: macOS doesn't say which there are");
        return;
    };
    let mut went = WENT.lock().unwrap();
    let from = from(&went, &now);
    let Some(to) = target(go, &now.kinds, from).filter(|to| *to != from) else { return };
    let Some(asked) = swipe(&mut went, now.display, from, to) else { return };
    drop(went);
    // Did it? (Not if another's been asked for since: that one looks.)
    cx.spawn(async move |cx| {
        cx.background_executor().timer(LOOKS).await;
        if WENT.lock().unwrap().as_ref().is_none_or(|w| w.at != asked) {
            return;
        }
        let Some(after) = macos::desktops().filter(|d| d.display == now.display) else { return };
        if after.at == to {
            FAILED.store(0, Ordering::Relaxed);
            return;
        }
        eprintln!("desktops: asked for {} from {}, of {}, and macOS is on {}", to + 1, from + 1, after.kinds.len(), after.at + 1);
        // (Somewhere else: you've gone on since. Nor while the mouse is
        // held, dragging: the Dock won't then.)
        if after.at != now.at || macos::mouse_held() || FAILED.fetch_add(1, Ordering::Relaxed) + 1 != ENOUGH {
            return;
        }
        cx.update(|cx| {
            // (As if Settings changed: the keys are let go, macOS's own on.)
            cx.update_global::<Settings, _>(|_, _| ());
            crate::shots::note("Desktops Didn't Switch".into(), "macOS isn't letting F2 switch them. Its own shortcuts are back, till F2 is opened again.".into(), None, cx);
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{Go, MOST, called, target};

    #[test]
    fn as_mission_control_calls_them() {
        // (The second's an app in full screen.)
        let kinds = [0, 4, 0];
        assert_eq!([0, 1, 2, 3].map(|at| called(&kinds, at)), [Some("Desktop 1".into()), Some("Full Screen".into()), Some("Desktop 2".into()), None]);
    }

    #[test]
    fn never_past_the_ends() {
        let four = [0; 4];
        assert_eq!(target(Go::Next, &four, 2), Some(3));
        assert_eq!(target(Go::Next, &four, 3), None);
        assert_eq!(target(Go::Previous, &four, 1), Some(0));
        assert_eq!(target(Go::Previous, &four, 0), None);
        assert_eq!(target(Go::To(4), &four, 0), Some(3));
        assert_eq!(target(Go::To(5), &four, 0), None);
        assert_eq!(target(Go::To(0), &four, 0), None);
        assert_eq!(target(Go::Next, &[], 0), None);
    }

    #[test]
    fn full_screen_apps_between() {
        // Desktop 1, an app in full screen, desktop 2, another app.
        let kinds = [0, 4, 0, 4];
        assert_eq!(target(Go::To(2), &kinds, 0), Some(2), "macOS counts desktops only");
        assert_eq!(target(Go::To(3), &kinds, 0), None);
        assert_eq!(target(Go::Next, &kinds, 0), Some(1), "the next may be an app");
        assert_eq!(target(Go::Next, &kinds, 2), Some(3));
    }

    #[test]
    fn keys() {
        for go in Go::all(20) {
            assert_eq!(Go::by_key(&go.key()), Some(go));
            assert!(crate::hotkeys::parse(&go.macos_keys()).is_some());
        }
        assert_eq!(Go::all(20).count(), 2 + MOST);
        assert_eq!(Go::all(4).count(), 6);
        assert_eq!(Go::by_key("desktop:0"), None);
        assert_eq!(Go::by_key("desktop:10"), None);
        assert_eq!(Go::by_key("window:next"), None);
    }
}
