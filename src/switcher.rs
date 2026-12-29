//! Switch Window, as ⌘Tab is used: the windows by when each was last used,
//! those on other desktops too, and gone to there at once (see
//! `desktops`). With Settings' `switch_window_cmd_tab`, on ⌘Tab itself
//! (and ⇧⌘Tab, back), macOS's own off while F2's open. (The list is Quick
//! Open's: see quick_panel.rs's `Switching`. In its other looks, pictures or
//! icons in rows, it's a panel of its own: see `switch_panel`.)

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{AnyWindowHandle, App, BorrowAppContext as _, Context, WeakEntity, Window};

use crate::macos::{self, AppWindow};
use crate::settings::Settings;

/// The keys, as hotkeys has them.
pub const CMD_TAB: &str = "cmd-tab";
pub const BACK: &str = "shift-cmd-tab";

/// A shortcut Switch Window's on, while it's held.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Keys {
    key: i32,
    /// Its modifiers, as CGEventFlags.
    held: u64,
}

/// What a key pressed meanwhile does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Press {
    /// So many windows on.
    Step(isize),
    /// So many rows down (in the list, windows on).
    Row(isize),
    Choose,
    Cancel,
}

const SHIFT: u64 = 0x20000;

impl Keys {
    /// None: there's nothing to hold (an F-key alone, say).
    pub fn of(shortcut: &str) -> Option<Keys> {
        let (key, modifiers) = crate::hotkeys::parse(shortcut)?;
        Some(Keys { key: key as i32, held: crate::hotkeys::flags(modifiers) }).filter(|keys| keys.held != 0)
    }

    pub fn held(self) -> bool {
        macos::keys_held(self.held)
    }

    /// The key again (with ⇧, if it isn't one of its own: back), the
    /// arrows, ` (back, as ⌘Tab has it), Return and escape. The rest do
    /// nothing: ⌘Q least of all.
    fn press(self, key: i32, shift: bool) -> Option<Press> {
        Some(match key {
            k if k == self.key => Press::Step(if shift && self.held & SHIFT == 0 { -1 } else { 1 }),
            124 => Press::Step(1),
            123 | 50 => Press::Step(-1),
            125 => Press::Row(1),
            126 => Press::Row(-1),
            36 | 76 => Press::Choose,
            53 => Press::Cancel,
            _ => return None,
        })
    }
}

/// The keys pressed while they're held, F2's till it's dropped.
pub struct Presses(Keys);

/// (And not gone through yet.)
static PRESSED: Mutex<Vec<(i32, bool)>> = Mutex::new(Vec::new());

impl Presses {
    pub fn of(keys: Keys) -> Presses {
        extern "C" fn pressed(key: i32, shift: bool) {
            PRESSED.lock().unwrap().push((key, shift));
        }
        PRESSED.lock().unwrap().clear();
        macos::switch_keys(keys.held, pressed);
        Presses(keys)
    }

    pub fn take(&self) -> Vec<Press> {
        std::mem::take(&mut *PRESSED.lock().unwrap()).into_iter().filter_map(|(key, shift)| self.0.press(key, shift)).collect()
    }
}

impl Drop for Presses {
    fn drop(&mut self) {
        macos::switch_keys_done();
    }
}

/// How long the keys are held before anything's shown: a quick press only
/// switches.
const HELD: Duration = Duration::from_millis(60);

/// What Switch Window's shown in, while its keys are held.
pub trait Holds: Sized + 'static {
    /// What was pressed since the last time, whether the keys still are, and
    /// `shown`: for long enough to show it. True once it's over.
    fn switch(&mut self, pressed: Vec<Press>, held: bool, shown: bool, window: &mut Window, cx: &mut Context<Self>) -> bool;
}

/// Have `panel` hear of the keys pressed while `keys` are held, till they're
/// let go or it's over.
pub fn hold<T: Holds>(keys: Keys, handle: AnyWindowHandle, panel: WeakEntity<T>, cx: &mut App) {
    let presses = Presses::of(keys);
    let since = Instant::now();
    cx.spawn(async move |cx| {
        loop {
            // (Just as it's to be shown, once.)
            let left = HELD.saturating_sub(since.elapsed());
            let wait = Duration::from_millis(8);
            cx.background_executor().timer(if left.is_zero() { wait } else { left.min(wait) }).await;
            // (In this order: pressed, then let go.)
            let held = keys.held();
            let pressed = presses.take();
            let done = handle.update(cx, |_, window, cx| {
                panel.update(cx, |this, cx| this.switch(pressed, held, since.elapsed() >= HELD, window, cx))
            });
            // (Or gone: one was clicked.)
            if !matches!(done, Ok(Ok(false))) {
                return;
            }
        }
    })
    .detach();
}

/// The windows used, by number, the last used first.
static USED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// (More than anyone goes back through.)
const KEPT: usize = 200;

/// An app came forward, or another desktop.
static CHANGED: OnceLock<UnboundedSender<()>> = OnceLock::new();

/// Accessibility's waited for.
static WAITING: AtomicBool = AtomicBool::new(false);

/// Whether Switch Window is on ⌘Tab. (In beta. Not without Accessibility:
/// there'd be no windows to list, and no ⌘Tab.)
pub fn on_cmd_tab(settings: &Settings) -> bool {
    settings.beta && settings.switch_window_cmd_tab && macos::accessibility(false)
}

pub fn init(cx: &mut App) {
    let (tx, mut rx) = unbounded();
    let _ = CHANGED.set(tx);
    cx.spawn(async move |cx| {
        while rx.next().await.is_some() {
            // (Once it's settled: going to a desktop, macOS brings the app
            // in front there forward, then the one that was asked for.)
            cx.background_executor().timer(Duration::from_millis(200)).await;
            while rx.try_recv().is_ok() {}
            // (Quick Open's up: F2's in front for it, not for a window.)
            if cx.update(|cx| crate::quick_panel::is_up(cx)) {
                continue;
            }
            // (And each app asked for its windows, so what a slow one last
            // said, listed when it's late, is lately too.)
            cx.background_executor()
                .spawn(async {
                    macos::front_window().map(used);
                    macos::app_windows();
                })
                .await;
        }
    })
    .detach();
    apply(cx);
    cx.observe_global::<Settings>(apply).detach();
}

fn apply(cx: &mut App) {
    let settings = Settings::get(cx);
    let asked = settings.beta && settings.switch_window_cmd_tab;
    let on = on_cmd_tab(settings);
    let used = asked || settings.shortcuts.contains_key("windows");
    for (id, key) in [(crate::hotkeys::SWITCH, CMD_TAB), (crate::hotkeys::SWITCH_BACK, BACK)] {
        if !crate::hotkeys::set(id, on.then_some(key)) {
            eprintln!("{key} couldn't be had");
        }
    }
    if used {
        macos::watch_fronts(changed);
        crate::quick_panel::warm_windows();
    }
    // (Till Accessibility's allowed: then as if Settings changed.)
    if asked && !on && !WAITING.swap(true, Ordering::Relaxed) {
        cx.spawn(async move |cx| {
            while !macos::accessibility(false) {
                cx.background_executor().timer(Duration::from_secs(5)).await;
            }
            WAITING.store(false, Ordering::Relaxed);
            cx.update(|cx| cx.update_global::<Settings, _>(|_, _| ()));
        })
        .detach();
    }
}

extern "C" fn changed() {
    if let Some(tx) = CHANGED.get() {
        let _ = tx.unbounded_send(());
    }
}

/// The windows, being listed since the shortcut was pressed (and when that
/// was), while its panel's still being made.
static LISTING: Mutex<Option<(Instant, JoinHandle<Option<Vec<AppWindow>>>)>> = Mutex::new(None);

/// Start listing them. On the main thread.
pub fn list_ahead() {
    *LISTING.lock().unwrap() = Some((Instant::now(), macos::app_windows_ahead()));
}

/// Those (or listed now, if they weren't, or a while ago), by when they were
/// last used. None without Accessibility. Not on the main thread.
pub fn windows() -> Option<Vec<AppWindow>> {
    let ahead = LISTING.lock().unwrap().take().filter(|(since, _)| since.elapsed() < Duration::from_millis(500));
    let windows = match ahead.map(|(_, listing)| listing.join()) {
        Some(Ok(windows)) => windows,
        _ => macos::app_windows(),
    }?;
    Some(order(windows, &USED.lock().unwrap()))
}

/// The window `id` is the one in front now.
fn used(id: u32) {
    let mut used = USED.lock().unwrap();
    used.retain(|u| *u != id);
    used.insert(0, id);
    used.truncate(KEPT);
}

/// `windows` (as `macos::app_windows` has them) by when they were last
/// used. Those on this desktop are as they're stacked: that's how they were
/// used.
/// Those on others go between, each before the first here that was used less
/// lately than it (one behind another was used before it, whatever `used`
/// says: a click from one of an app's windows to its next isn't told).
/// Then those never used, and those minimized or hidden.
fn order(windows: Vec<AppWindow>, used: &[u32]) -> Vec<AppWindow> {
    let rank = |w: &AppWindow| used.iter().position(|u| *u == w.id).unwrap_or(usize::MAX);
    let (away, shown): (Vec<_>, Vec<_>) = windows.into_iter().partition(|w| w.minimized || w.hidden);
    let (mut elsewhere, here): (Vec<_>, Vec<_>) = shown.into_iter().partition(|w| w.elsewhere);
    elsewhere.sort_by_key(rank);
    let mut lately: Vec<usize> = here.iter().map(rank).collect();
    for i in (1..lately.len()).rev() {
        lately[i - 1] = lately[i - 1].min(lately[i]);
    }
    let mut out = Vec::with_capacity(here.len() + elsewhere.len() + away.len());
    let mut elsewhere = elsewhere.into_iter().peekable();
    for (i, (window, lately)) in here.into_iter().zip(lately).enumerate() {
        // (The first is the one you're in.)
        while i > 0 && elsewhere.peek().is_some_and(|e| rank(e) < lately) {
            out.extend(elsewhere.next());
        }
        out.push(window);
    }
    out.extend(elsewhere);
    out.extend(away);
    out
}

/// Bring a window forward: one on another desktop, once we're there
/// (`at_once`, in beta: else macOS slides to it). Not on the main thread.
pub fn focus(pid: i32, id: u32, at_once: bool) {
    if at_once && crate::desktops::available() {
        crate::desktops::to_window(id);
    }
    if macos::focus_window(pid, id) {
        used(id);
    }
}

#[cfg(test)]
mod tests {
    use super::{Keys, Press, order};
    use crate::macos::AppWindow;

    fn w(id: u32) -> AppWindow {
        AppWindow { pid: 1, id, title: id.to_string(), app: "App".into(), path: "/App.app".into(), minimized: false, hidden: false, elsewhere: false, w: 800., h: 600. }
    }
    fn far(id: u32) -> AppWindow {
        AppWindow { elsewhere: true, ..w(id) }
    }
    fn ids(windows: Vec<AppWindow>, used: &[u32]) -> Vec<u32> {
        order(windows, used).into_iter().map(|w| w.id).collect()
    }

    #[test]
    fn back_and_forth_between_desktops() {
        // In 3, come from 1 on another desktop: back is 1, though 4's here.
        assert_eq!(ids(vec![w(3), w(4), far(2), far(1)], &[3, 1]), [3, 1, 4, 2]);
        // And there again.
        assert_eq!(ids(vec![w(1), w(2), far(4), far(3)], &[1, 3]), [1, 3, 2, 4]);
    }

    #[test]
    fn keys() {
        let cmd_tab = Keys::of(super::CMD_TAB).unwrap();
        assert_eq!(cmd_tab.held, 0x100000);
        assert_eq!(cmd_tab.press(48, false), Some(Press::Step(1)));
        assert_eq!(cmd_tab.press(48, true), Some(Press::Step(-1)));
        assert_eq!(cmd_tab.press(124, false), Some(Press::Step(1)));
        assert_eq!(cmd_tab.press(126, false), Some(Press::Row(-1)));
        assert_eq!(cmd_tab.press(53, false), Some(Press::Cancel));
        // (⌘Q.)
        assert_eq!(cmd_tab.press(12, false), None);
        // (⇧ its own: on.)
        assert_eq!(Keys::of("shift-alt-w").unwrap().press(13, true), Some(Press::Step(1)));
        assert_eq!(Keys::of("f5"), None);
    }

    #[test]
    fn here_as_stacked() {
        assert_eq!(ids(vec![w(1), w(2), w(3)], &[]), [1, 2, 3]);
        // From 2 to 1, both an app's: not told, but 1's in front of it.
        assert_eq!(ids(vec![w(1), w(2), w(3), far(9)], &[2, 9, 3]), [1, 2, 9, 3]);
        // The one you're in is first, whatever else.
        assert_eq!(ids(vec![w(5), w(6), far(9)], &[9, 6]), [5, 9, 6]);
    }

    #[test]
    fn away_last() {
        let minimized = AppWindow { minimized: true, ..w(2) };
        let hidden = AppWindow { hidden: true, ..far(7) };
        assert_eq!(ids(vec![w(1), minimized, hidden, w(3), far(8)], &[1, 2, 7]), [1, 3, 8, 2, 7]);
        // Nothing here: the others.
        assert_eq!(ids(vec![far(8), far(9)], &[9]), [9, 8]);
        assert_eq!(ids(vec![], &[9]), [0; 0]);
    }
}
