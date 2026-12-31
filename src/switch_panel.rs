//! Switch Window's other looks (Settings › Windows), up while its keys are
//! held: the windows in rows in the middle of the screen, a picture of each,
//! as Windows' Alt+Tab has them, or its app's icon, as macOS's ⌘Tab does.
//! (The list is Quick Open's: see quick_panel.rs.)
//!
//! It never has the keyboard: the app you're in keeps it, and what's pressed
//! comes from `switcher::hold`. The pictures are the window server's, taken
//! once it's shown (a quick press only switches), some 10 ms each; till a
//! window's is in, the one from last time, kept a few minutes, or its app's
//! icon.
//!
//! The pointer on a window shows a button that closes it. The panel stays up,
//! for the next; and then letting go of the keys leaves you where you are
//! (`SwitchPanel::staying`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::commands::Run;
use crate::finder::items::file_image;
use crate::listing::Entry;
use crate::macos::{self, AppWindow};
use crate::quick_panel::{self, kept_icon};
use crate::settings::{Settings, SwitchLook, SwitchSize};
use crate::style::{Palette, SEMIBOLD, trimmed_symbol};
use crate::switcher::{self, Holds, Keys, Press};

const RADIUS: f32 = 18.;
/// From the panel's edge to the windows, between them, and from a window's
/// edge to what's in it.
const PAD: f32 = 12.;
const GAP: f32 = 4.;
const INSET: f32 = 9.;
/// A window's app and title, over its picture.
const HEADER: f32 = 26.;
/// The close button, and how far it is from the edges of the window's corner.
const CLOSE: f32 = 22.;
const CORNER: f32 = 5.;
/// The title of the one picked, under the icons, and the room for it.
const CAPTION: f32 = 34.;
const CAPTION_WIDTH: f32 = 440.;
/// Pictures and icons aren't made smaller than this to fit.
const LEAST_PICTURE: f32 = 80.;
const LEAST_ICON: f32 = 40.;
/// How wide a picture's room gets, for its height: an ultrawide screen's
/// whole width still fills it.
const WIDEST: f32 = 2.5;
/// How long the pictures are kept after it's gone, to come up with again.
const KEPT_FOR: Duration = Duration::from_secs(300);
/// Pictures taken at once.
const AT_ONCE: usize = 3;

/// The panel, while it's up.
#[derive(Default)]
struct Up(Option<(AnyWindowHandle, WeakEntity<SwitchPanel>)>);

impl Global for Up {}

/// The windows' pictures, by number; and how many times it's been up (to
/// tell, once it's time to let go of them, whether it's been since).
#[derive(Default)]
struct Pictures(HashMap<u32, Arc<RenderImage>>, u64);

impl Global for Pictures {}

/// Whether Switch Window looks like this, not the list. (Without
/// Accessibility it's the list, which says so: there'd be no windows.)
pub fn on(cx: &App) -> bool {
    let settings = Settings::get(cx);
    settings.beta && settings.switch_window_look != SwitchLook::List && macos::accessibility(false)
}

/// Switch Window, by its shortcut, as `quick_panel::switch_window` does.
pub fn switch(back: bool, keys: Keys, cx: &mut App) {
    let by = if back { -1 } else { 1 };
    if let Some((_, panel)) = cx.try_global::<Up>().and_then(|up| up.0.clone())
        && panel.update(cx, |this, cx| this.next(by, cx)).is_ok()
    {
        return;
    }
    quick_panel::take_down(cx);
    switcher::list_ahead();
    if let Some((handle, panel)) = open(by, cx) {
        switcher::hold(keys, handle, panel, cx);
    }
}

/// An app's icon came in: drawn, if it's up.
pub fn icon_ready(cx: &mut App) {
    if let Some((_, panel)) = cx.try_global::<Up>().and_then(|up| up.0.clone()) {
        let _ = panel.update(cx, |_, cx| cx.notify());
    }
}

/// Made hidden, on the screen Quick Open comes up on (see `appear`).
fn open(steps: isize, cx: &mut App) -> Option<(AnyWindowHandle, WeakEntity<SwitchPanel>)> {
    let display = crate::screens::for_quick_open(Settings::get(cx).quick_open_screen, cx)?;
    let screen = display.bounds().size;
    // (Its size once the windows are listed.)
    let made = size(px(640.), px(240.));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds { origin: point((screen.width - made.width) / 2., (screen.height - made.height) / 2.), size: made })),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id: Some(display.id()),
        window_background: WindowBackgroundAppearance::Transparent,
        show: false,
        focus: false,
        ..Default::default()
    };
    let mut built = None;
    let opened = cx.open_window(options, |window, cx| {
        let panel = cx.new(|cx| SwitchPanel::new(steps, screen, window, cx));
        built = Some(panel.downgrade());
        panel
    });
    match opened {
        Ok(handle) => {
            let up = (AnyWindowHandle::from(handle), built?);
            cx.set_global(Up(Some(up.clone())));
            Some(up)
        }
        Err(e) => {
            eprintln!("couldn't open Switch Window: {e}");
            None
        }
    }
}

/// A window, to be shown.
struct Tile {
    window: AppWindow,
    /// Its app, for its icon.
    app: Option<Entry>,
    /// Where it is, if it's not here.
    away: Option<SharedString>,
    /// It has a close button (once that's looked up).
    closes: bool,
    /// Its close button's been pressed.
    closing: bool,
}

impl Tile {
    fn of(window: AppWindow) -> Tile {
        let away = match &window {
            w if w.minimized => Some("Minimized"),
            w if w.hidden => Some("Hidden"),
            // (Which one, once it's looked up.)
            w if w.elsewhere => Some("Another Desktop"),
            _ => None,
        };
        Tile { app: Entry::from_path(window.path.clone()), away: away.map(Into::into), closes: false, closing: false, window }
    }

    fn title(&self) -> SharedString {
        let w = &self.window;
        if w.title.trim().is_empty() { w.app.clone() } else { w.title.clone() }.into()
    }

    /// Its width over its height.
    fn shape(&self) -> f32 {
        let w = &self.window;
        if w.w > 0. && w.h > 0. { w.w / w.h } else { 1.5 }
    }
}

/// Where the windows go.
#[derive(Clone, PartialEq, Debug, Default)]
struct Layout {
    /// How tall their pictures are (or their icons).
    tall: f32,
    /// How wide each is, all of it.
    widths: Vec<f32>,
    rows: Vec<Range<usize>>,
    /// How many rows there's room for.
    room: usize,
}

/// The one `by` on from the first of `n`, or, if that isn't `here`, from
/// before it.
fn from_first(here: bool, by: isize, n: usize) -> usize {
    (by - isize::from(!here)).rem_euclid(n.max(1) as isize) as usize
}

/// How wide a row of these is.
fn across(widths: &[f32]) -> f32 {
    widths.iter().sum::<f32>() + GAP * widths.len().saturating_sub(1) as f32
}

/// As many in each row as fit in `most`, in order.
fn broken(widths: &[f32], most: f32) -> Vec<Range<usize>> {
    let mut rows: Vec<Range<usize>> = Vec::new();
    for at in 0..widths.len() {
        match rows.last_mut() {
            Some(row) if across(&widths[row.start..=at]) <= most => row.end = at + 1,
            _ => rows.push(at..at + 1),
        }
    }
    rows
}

impl Layout {
    /// Windows of these shapes (width over height) in as much as `most`, their
    /// pictures `tall`, or as much smaller as it takes for all to fit, down
    /// to `least`. (Still too many: as many rows as there's room for.)
    /// `around` is what each has over and under its picture.
    fn of(shapes: &[f32], most: (f32, f32), tall: f32, least: f32, around: f32) -> Layout {
        let mut tall = tall;
        loop {
            // (Not so narrow there's no room for a title, nor so wide that
            // one takes the row.)
            let widths: Vec<f32> = shapes.iter().map(|shape| ((tall * shape).clamp(tall, tall * WIDEST) + 2. * INSET).round()).collect();
            let mut rows = broken(&widths, most.0);
            let row = tall + around + GAP;
            let room = (((most.1 + GAP) / row) as usize).max(1);
            if rows.len() > room && tall > least {
                tall = (tall * 0.92).max(least);
                continue;
            }
            // As even as they go: the narrowest it can be in as many rows.
            let (mut narrow, mut wide) = (0f32, most.0);
            while rows.len() > 1 && wide - narrow > 1. {
                let half = (narrow + wide) / 2.;
                let tried = broken(&widths, half);
                if tried.len() == rows.len() { (rows, wide) = (tried, half) } else { narrow = half }
            }
            return Layout { tall, widths, rows, room };
        }
    }

    fn width(&self) -> f32 {
        self.rows.iter().map(|row| across(&self.widths[row.clone()])).fold(0., f32::max)
    }

    fn row_of(&self, at: usize) -> usize {
        self.rows.iter().position(|row| row.contains(&at)).unwrap_or(0)
    }

    /// Where the middle of one is across, from its row's middle (they're
    /// all centered).
    fn middle(&self, at: usize) -> f32 {
        let row = self.rows[self.row_of(at)].clone();
        across(&self.widths[row.start..=at]) - self.widths[at] / 2. - across(&self.widths[row]) / 2.
    }

    /// The one over or under `at`, `by` rows on, and round again. (In one
    /// row: the next.)
    fn vertically(&self, at: usize, by: isize) -> usize {
        if self.rows.len() < 2 {
            return (at as isize + by).rem_euclid(self.widths.len().max(1) as isize) as usize;
        }
        let to = (self.row_of(at) as isize + by).rem_euclid(self.rows.len() as isize) as usize;
        let from = self.middle(at);
        self.rows[to].clone().min_by(|a, b| (self.middle(*a) - from).abs().total_cmp(&(self.middle(*b) - from).abs())).unwrap_or(at)
    }
}

struct SwitchPanel {
    look: SwitchLook,
    size: SwitchSize,
    tiles: Vec<Tile>,
    listed: bool,
    selected: usize,
    /// So many on from the window you're in, picked once they're listed.
    steps: isize,
    /// A window was closed: none's picked, and letting go stays here, till
    /// one is by the keys.
    staying: bool,
    /// The keys were let go (or Return pressed): it switches once they're
    /// listed.
    let_go: bool,
    layout: Layout,
    /// The first row shown, if they don't all fit.
    from: usize,
    /// On screen, or about to be.
    shown: bool,
    /// Where the pointer was as it came up (under it, mostly): it picks once
    /// it's moved from there.
    pointer: Option<Point<Pixels>>,
    pointing: bool,
    palette: Palette,
    /// Its screen's size, and its pixels per point.
    screen: Size<Pixels>,
    scale: f32,
    /// Its window's NSView.
    view: *mut std::ffi::c_void,
}

impl SwitchPanel {
    fn new(steps: isize, screen: Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let listing = cx.background_executor().spawn(async { switcher::windows().unwrap_or_default().into_iter().map(Tile::of).collect::<Vec<_>>() });
        cx.spawn(async move |this, cx| {
            let tiles = listing.await;
            this.update(cx, |this, cx| this.list(tiles, cx)).ok();
        })
        .detach();
        cx.default_global::<Pictures>().1 += 1;
        let settings = Settings::get(cx);
        SwitchPanel {
            look: settings.switch_window_look,
            size: settings.switch_window_size,
            tiles: Vec::new(),
            listed: false,
            selected: 0,
            steps,
            staying: false,
            let_go: false,
            layout: Layout::default(),
            from: 0,
            shown: false,
            pointer: None,
            pointing: false,
            palette: Palette::for_window(window),
            screen,
            scale: window.scale_factor(),
            view: match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
                Ok(RawWindowHandle::AppKit(appkit)) => appkit.ns_view.as_ptr(),
                _ => std::ptr::null_mut(),
            },
        }
    }

    fn pictures(&self) -> bool {
        self.look == SwitchLook::Previews
    }

    /// The windows, listed.
    fn list(&mut self, tiles: Vec<Tile>, cx: &mut Context<Self>) {
        self.tiles = tiles;
        self.listed = true;
        if self.tiles.is_empty() {
            return cx.notify();
        }
        self.selected = self.from_here(self.steps);
        self.lay_out(false);
        self.name_desktops(cx);
        // (Those that are gone, their pictures too.)
        let there: HashSet<u32> = self.tiles.iter().map(|t| t.window.id).collect();
        let gone = cx.default_global::<Pictures>().0.extract_if(|id, _| !there.contains(id)).map(|(_, image)| image).collect();
        crate::icons::free(gone, cx);
        cx.notify();
    }

    /// The one `by` on from the window you're in: the first. (None on this
    /// desktop: from before the first.)
    fn from_here(&self, by: isize) -> usize {
        from_first(self.tiles.first().is_some_and(|t| t.away.is_none()), by, self.tiles.len())
    }

    /// Where they go: as big as Settings say, or, laid out `again` with fewer,
    /// as big as they were and no wider (from two rows into one long one,
    /// they'd all be somewhere else).
    fn lay_out(&mut self, again: bool) {
        let before = again.then(|| (self.layout.tall, self.layout.width()));
        let (w, h) = (f32::from(self.screen.width), f32::from(self.screen.height));
        // (Not all the way across a wide screen: too far to look.)
        let most = (before.map_or((w * 0.9).min(h * 1.7) - 2. * PAD, |b| b.1), h * 0.8 - 2. * PAD);
        let tall = before.map(|b| b.0);
        self.layout = if self.pictures() {
            let set = match self.size {
                SwitchSize::Small => 110.,
                SwitchSize::Medium => 160.,
                SwitchSize::Large => 230.,
            };
            Layout::of(&self.tiles.iter().map(Tile::shape).collect::<Vec<_>>(), most, tall.unwrap_or(set), LEAST_PICTURE, HEADER + 2. * INSET)
        } else {
            let set = match self.size {
                SwitchSize::Small => 56.,
                SwitchSize::Medium => 84.,
                SwitchSize::Large => 120.,
            };
            Layout::of(&vec![1.; self.tiles.len()], (most.0, most.1 - CAPTION), tall.unwrap_or(set), LEAST_ICON, 2. * INSET)
        };
        self.reveal();
    }

    /// Which desktop each of those on another is on.
    fn name_desktops(&self, cx: &mut Context<Self>) {
        let ids: Vec<u32> = self.tiles.iter().map(|t| &t.window).filter(|w| w.elsewhere && !w.minimized && !w.hidden).map(|w| w.id).collect();
        if ids.is_empty() {
            return;
        }
        let named = cx.background_executor().spawn(async move { ids.into_iter().filter_map(|id| Some((id, crate::desktops::name_of(id)?))).collect::<HashMap<_, _>>() });
        cx.spawn(async move |this, cx| {
            let mut named = named.await;
            this.update(cx, |this, cx| {
                for tile in &mut this.tiles {
                    if let Some(name) = named.remove(&tile.window.id) {
                        tile.away = Some(name.into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Its shortcut pressed again: `by` windows on.
    fn next(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.staying && !self.tiles.is_empty() {
            self.pick(self.from_here(by), cx);
        } else if self.listed {
            self.pick((self.selected as isize + by).rem_euclid(self.tiles.len().max(1) as isize) as usize, cx);
        } else {
            self.steps += by;
        }
    }

    fn pick(&mut self, at: usize, cx: &mut Context<Self>) {
        self.selected = at;
        self.staying = false;
        self.reveal();
        cx.notify();
    }

    /// The row the one picked is in, among those shown.
    fn reveal(&mut self) {
        let row = self.layout.row_of(self.selected);
        self.from = self.from.clamp((row + 1).saturating_sub(self.layout.room), row);
    }

    /// The pointer's on one: picked, once it's moved. (Not once one's been
    /// closed: it's on its way to the next's button, or off.)
    fn point(&mut self, at: usize, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let first = *self.pointer.get_or_insert(pointer);
        self.pointing |= (pointer.x - first.x).abs() + (pointer.y - first.y).abs() > px(2.);
        if self.pointing && !self.staying && self.selected != at {
            self.pick(at, cx);
        }
    }

    /// How big it is: what's in it, and its edges.
    fn measure(&self) -> (f32, f32) {
        if self.tiles.is_empty() {
            return (320., 96.);
        }
        let rows = self.layout.rows.len().min(self.layout.room) as f32;
        let one = self.layout.tall + 2. * INSET + if self.pictures() { HEADER } else { 0. };
        let (w, h) = (self.layout.width(), rows * one + (rows - 1.) * GAP);
        if self.pictures() { (w + 2. * PAD, h + 2. * PAD) } else { (w.max(CAPTION_WIDTH) + 2. * PAD, h + CAPTION + 2. * PAD) }
    }

    /// On screen, whole (as `QuickPanel::appear`), and the pictures taken.
    fn appear(&mut self, cx: &mut Context<Self>) {
        if self.view.is_null() || std::mem::replace(&mut self.shown, true) {
            return;
        }
        let (view, (w, h)) = (self.view, self.measure());
        // (A task, not now: it resizes it, which calls back into the window.)
        cx.spawn_with_priority(Priority::High, async move |_| {
            macos::panel_prepare_centered(view, RADIUS as f64, w as f64, h as f64);
            macos::panel_present(view, false);
        })
        .detach();
        self.take_pictures(cx);
        self.look_up_buttons(cx);
    }

    /// Which can be closed. (A millisecond or three each, more for one that
    /// can't: not for a quick press.)
    fn look_up_buttons(&self, cx: &mut Context<Self>) {
        let ids: Vec<(i32, u32)> = self.tiles.iter().map(|t| (t.window.pid, t.window.id)).collect();
        let found = cx.background_executor().spawn(async move { ids.into_iter().filter(|(pid, id)| macos::window_closable(*pid, *id)).map(|(_, id)| id).collect::<HashSet<_>>() });
        cx.spawn(async move |this, cx| {
            let closable = found.await;
            this.update(cx, |this, cx| {
                for tile in &mut this.tiles {
                    tile.closes = closable.contains(&tile.window.id);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Its close button clicked: closed, the panel staying up. One that
    /// won't (it asks to save, say) is picked: let go, and you're there.
    fn close_window(&mut self, id: u32, cx: &mut Context<Self>) {
        let Some(tile) = self.tiles.iter_mut().find(|t| t.window.id == id && !t.closing) else { return };
        tile.closing = true;
        let pid = tile.window.pid;
        self.staying = true;
        cx.notify();
        let closing = cx.background_executor().spawn(async move { macos::close_window(pid, id) });
        cx.spawn(async move |this, cx| {
            let gone = closing.await;
            this.update(cx, |this, cx| {
                let Some(at) = this.tiles.iter().position(|t| t.window.id == id) else { return };
                if gone {
                    return this.closed(at, cx);
                }
                this.tiles[at].closing = false;
                if this.staying {
                    this.pick(at, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The one at `at` is gone: the rest closer together, as big as they
    /// were.
    fn closed(&mut self, at: usize, cx: &mut Context<Self>) {
        let tile = self.tiles.remove(at);
        let picture = cx.default_global::<Pictures>().0.remove(&tile.window.id);
        crate::icons::free(picture.into_iter().collect(), cx);
        // (What's picked stays picked; if that's what went, the next.)
        self.selected = (self.selected - usize::from(self.selected > at)).min(self.tiles.len().saturating_sub(1));
        self.lay_out(true);
        let (view, (w, h)) = (self.view, self.measure());
        // (A task, as in `appear`.)
        cx.spawn(async move |_, _| macos::panel_fit_centered(view, w as f64, h as f64)).detach();
        cx.notify();
    }

    /// Each window as it is now, the one picked first; each shown as it's
    /// in. (They stop once it's gone.)
    fn take_pictures(&self, cx: &mut Context<Self>) {
        if !self.pictures() || !macos::capture_allowed() {
            return;
        }
        let mut jobs: VecDeque<(u32, bool, (u32, u32))> = VecDeque::new();
        for (tile, width) in self.tiles.iter().zip(&self.layout.widths) {
            let (w, h) = ((width - 2. * INSET) * self.scale, self.layout.tall * self.scale);
            // (From its pixels, if there'd be too few by its points.)
            let best = tile.window.w < w || tile.window.h < h;
            jobs.push_back((tile.window.id, best, (w.round() as u32, h.round() as u32)));
        }
        if let Some(picked) = jobs.remove(self.selected) {
            jobs.push_front(picked);
        }
        let jobs = Arc::new(Mutex::new(jobs));
        let (tx, mut taken) = unbounded();
        for _ in 0..AT_ONCE {
            let (jobs, tx) = (jobs.clone(), tx.clone());
            cx.background_executor()
                .spawn(async move {
                    while !tx.is_closed() {
                        let Some((id, best, most)) = jobs.lock().unwrap().pop_front() else { return };
                        if let Some(image) = macos::window_picture(id, best, most) {
                            let _ = tx.unbounded_send((id, Arc::new(image)));
                        }
                    }
                })
                .detach();
        }
        cx.spawn(async move |this, cx| {
            while let Some((id, image)) = taken.next().await {
                let up = this.update(cx, |_, cx| {
                    let before = cx.default_global::<Pictures>().0.insert(id, image);
                    crate::icons::free(before.into_iter().collect(), cx);
                    cx.notify();
                });
                if up.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// To the one at `at`.
    fn choose(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        // (On its way out.)
        if self.tiles.get(at).is_some_and(|t| t.closing) {
            return;
        }
        let chosen = self.tiles.get(at).map(|t| Run::FocusWindow { pid: t.window.pid, id: t.window.id, here: t.away.is_none() });
        self.close(window, cx);
        if let Some(run) = chosen {
            // (After it's gone.)
            cx.defer(move |cx| {
                crate::commands::run(run, cx);
            });
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.set_global(Up(None));
        window.remove_window();
        // (Its pictures, let go of if it's not up again for a while.)
        let pictures = cx.default_global::<Pictures>();
        if pictures.0.is_empty() {
            return;
        }
        let times = pictures.1;
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(KEPT_FOR).await;
            cx.update(|cx| {
                let pictures = cx.default_global::<Pictures>();
                if pictures.1 == times {
                    pictures.0 = HashMap::new();
                }
            });
        })
        .detach();
    }

    fn icon(&self, tile: &Tile, size: f32, cx: &mut App) -> Option<AnyElement> {
        let app = tile.app.as_ref()?;
        Some(file_image(kept_icon(app, (size * self.scale).round() as u32, cx), app, size, self.palette.accent))
    }

    /// Where it is, on its picture's corner.
    fn away(&self, tile: &Tile) -> Option<Div> {
        let away = tile.away.clone()?;
        // (Dark whatever's under it, as it's on a picture.)
        Some(div().px(px(7.)).py(px(2.)).rounded(px(6.)).bg(black().opacity(0.62)).text_size(px(11.)).line_height(px(15.)).text_color(white()).child(away))
    }

    /// Closes it: in its corner, while the pointer's on it.
    fn close_button(&self, tile: &Tile, window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let id = tile.window.id;
        (tile.closes && !tile.closing).then(|| {
            div()
                .id(("close", id as usize))
                .role(Role::Button)
                .aria_label(format!("Close {}", tile.title()))
                .size(px(CLOSE))
                .rounded_full()
                // (Dark whatever's under it, as `away`, with an edge for a
                // dark picture.)
                .bg(black().opacity(0.62))
                .border_1()
                .border_color(white().opacity(0.28))
                .flex()
                .items_center()
                .justify_center()
                .invisible()
                .group_hover("window", |s| s.visible())
                .hover(|s| s.bg(rgb(0xff453a)))
                .child(trimmed_symbol("xmark", 10., SEMIBOLD, white(), window))
                .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                    // (Not the window under it, to go to. And a double click
                    // closes one, not the one that's come to be there too.)
                    cx.stop_propagation();
                    if e.click_count() < 2 {
                        this.close_window(id, cx);
                    }
                }))
        })
    }

    fn render_tile(&self, at: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let (tile, palette) = (&self.tiles[at], self.palette);
        let on = at == self.selected && !self.staying;
        let close = self.close_button(tile, window, cx);
        let (wide, tall) = (self.layout.widths[at] - 2. * INSET, self.layout.tall);
        let shown = if self.pictures() {
            // (The window's own shape, in the room there is.)
            let (w, h) = (wide.min(tall * tile.shape()), tall.min(wide / tile.shape()));
            let shape = div().relative().w(px(w)).h(px(h)).flex_shrink_0();
            let picture = match cx.default_global::<Pictures>().0.get(&tile.window.id).cloned() {
                // (Faded, if the window's not to be seen. A hairline round it: a
                // dark window's lost on a dark panel, a white one on a light.)
                Some(image) => shape
                    .child(img(image).size_full().object_fit(ObjectFit::Contain).rounded(px(6.)).when(tile.window.minimized || tile.window.hidden, |i| i.opacity(0.6)))
                    .child(div().absolute().inset_0().rounded(px(6.)).border_1().border_color(palette.label.opacity(0.14))),
                None => shape.rounded(px(6.)).bg(palette.label.opacity(0.06)).flex().items_center().justify_center().children(self.icon(tile, (tall * 0.4).round(), cx)),
            }
            .children(self.away(tile).map(|away| div().absolute().left(px(6.)).bottom(px(6.)).child(away)));
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(("title", tile.window.id as usize))
                        .h(px(HEADER))
                        .pb(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        // (Room for the close button.)
                        .when(tile.closes && !tile.closing, |d| d.group_hover("window", |s| s.pr(px(CORNER + CLOSE + 4. - INSET))))
                        .children(self.icon(tile, 18., cx))
                        .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(tile.title())),
                )
                .child(div().w(px(wide)).h(px(tall)).flex().items_center().justify_center().child(picture))
                .into_any_element()
        } else {
            div().size(px(tall)).children(self.icon(tile, tall, cx)).into_any_element()
        };
        div()
            .id(("window", tile.window.id as usize))
            .group("window")
            .relative()
            .role(Role::Button)
            .aria_label(tile.title())
            .w(px(self.layout.widths[at]))
            .flex_shrink_0()
            .p(px(INSET - 2.))
            .rounded(px(12.))
            .border_2()
            .border_color(if on { palette.accent } else { transparent_black() })
            .when(on, |d| d.bg(palette.label.opacity(0.09)))
            .when(!on, |d| d.hover(|s| s.bg(palette.label.opacity(0.05))))
            .when(tile.closing, |d| d.opacity(0.35))
            .child(shown)
            // (From inside its border, 2 wide.)
            .children(close.map(|close| close.absolute().right(px(CORNER - 2.)).top(px(CORNER - 2.))))
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| this.point(at, e.position, cx)))
            // (Not a double click's second, on the close button of one that
            // was here.)
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                if e.click_count() < 2 {
                    this.choose(at, window, cx);
                }
            }))
            .into_any_element()
    }
}

impl Holds for SwitchPanel {
    fn switch(&mut self, pressed: Vec<Press>, held: bool, shown: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for press in pressed {
            match press {
                Press::Step(by) => self.next(by, cx),
                Press::Row(by) if self.listed && !self.tiles.is_empty() && !self.staying => self.pick(self.layout.vertically(self.selected, by), cx),
                Press::Row(by) => self.next(by, cx),
                Press::Choose => self.let_go = true,
                Press::Cancel => {
                    self.close(window, cx);
                    return true;
                }
            }
        }
        self.let_go |= !held;
        // (Not listed yet: once they are.)
        if !self.listed {
            return false;
        }
        if self.let_go {
            if self.staying { self.close(window, cx) } else { self.choose(self.selected, window, cx) }
            return true;
        }
        if shown {
            self.appear(cx);
        }
        false
    }
}

impl Render for SwitchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let rows: Vec<Range<usize>> = self.layout.rows.iter().skip(self.from).take(self.layout.room).cloned().collect();
        let rows: Vec<AnyElement> =
            rows.into_iter().map(|row| div().flex().justify_center().gap(px(GAP)).children(row.map(|at| self.render_tile(at, window, cx)).collect::<Vec<_>>()).into_any_element()).collect();
        // (Under the icons: which window, if one's picked.)
        let caption = self.tiles.get(self.selected).filter(|_| !self.pictures()).map(|tile| {
            if self.staying {
                return div().h(px(CAPTION));
            }
            // (Its app, unless that's its title too, and where it is.)
            let app = Some(tile.window.app.clone()).filter(|app| tile.title().as_ref() != app);
            let about = app.into_iter().chain(tile.away.as_ref().map(|away| away.to_string())).collect::<Vec<_>>().join(" · ");
            div()
                .h(px(CAPTION))
                .pt(px(8.))
                .px(px(8.))
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_size(px(13.))
                .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(tile.title()))
                .child(div().flex_shrink_0().text_color(palette.secondary).child(about))
        });
        div()
            .size_full()
            .p(px(PAD - 1.))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(GAP))
            .rounded(px(RADIUS))
            .bg(quick_panel::panel_color(&palette, window))
            .border_1()
            .border_color(palette.glass_border)
            .overflow_hidden()
            .font_family(quick_panel::font(Settings::get(cx)).0)
            .text_size(px(12.))
            .text_color(palette.label)
            .children(rows)
            .children(caption)
            .when(self.listed && self.tiles.is_empty(), |d| d.child(div().text_center().text_size(px(13.)).text_color(palette.secondary).child("No windows open.")))
    }
}

#[cfg(test)]
mod tests {
    use super::{GAP, INSET, Layout, WIDEST, across, broken, from_first};

    fn laid_out(n: usize, most: (f32, f32)) -> Layout {
        Layout::of(&vec![1.5; n], most, 160., 80., 40.)
    }

    #[test]
    fn rows_fit() {
        let widths = [100., 100., 100.];
        assert_eq!(broken(&widths, 300. + 2. * GAP), std::slice::from_ref(&(0..3)));
        assert_eq!(broken(&widths, 299. + 2. * GAP), [0..2, 2..3]);
        // One too wide still gets a row.
        assert_eq!(broken(&widths, 50.), [0..1, 1..2, 2..3]);
        assert!(broken(&[], 50.).is_empty());
    }

    #[test]
    fn one_row_as_asked() {
        let layout = laid_out(3, (1300., 800.));
        assert_eq!((layout.tall, layout.rows.len()), (160., 1));
        assert_eq!(layout.width(), 3. * (240. + 2. * INSET) + 2. * GAP);
    }

    /// Five where four fit: not four and one.
    #[test]
    fn even_rows() {
        let layout = laid_out(5, (4. * (240. + 2. * INSET) + 3. * GAP, 800.));
        assert_eq!(layout.rows, [0..3, 3..5]);
    }

    #[test]
    fn smaller_till_they_fit() {
        let most = (1300., 700.);
        let layout = laid_out(24, most);
        assert!(layout.tall < 160. && layout.tall > 80., "{}", layout.tall);
        assert!(layout.rows.len() <= layout.room);
        assert!(layout.rows.iter().all(|row| across(&layout.widths[row.clone()]) <= most.0));
        assert!(layout.rows.len() as f32 * (layout.tall + 40. + GAP) - GAP <= most.1);
        assert_eq!(layout.rows.iter().map(|r| r.len()).sum::<usize>(), 24);
        // Far too many: as small as they go, and as many rows as there's room for.
        let layout = laid_out(300, most);
        assert_eq!((layout.tall, layout.room), (80., 5));
        assert!(layout.rows.len() > 5);
    }

    /// Up and down go to the nearest, and round again.
    #[test]
    fn up_and_down() {
        // (Three over two, centered.)
        let layout = laid_out(5, (4. * (240. + 2. * INSET) + 3. * GAP, 800.));
        assert_eq!([0, 1, 2].map(|at| layout.vertically(at, 1)), [3, 3, 4]);
        assert_eq!(layout.vertically(3, 1), 0);
        assert_eq!(layout.vertically(4, -1), 1);
        // One row: the next.
        let layout = laid_out(3, (1300., 800.));
        assert_eq!([layout.vertically(2, 1), layout.vertically(0, -1)], [0, 2]);
    }

    #[test]
    fn on_from_where_you_are() {
        assert_eq!([1, 2, -1].map(|by| from_first(true, by, 4)), [1, 2, 3]);
        // No window here: the first is the one before.
        assert_eq!([1, 2, -1].map(|by| from_first(false, by, 4)), [0, 1, 2]);
        assert_eq!(from_first(false, 1, 0), 0);
    }

    /// A tall window's still wide enough for a title; a very wide one isn't
    /// the whole row.
    #[test]
    fn odd_shapes() {
        let layout = Layout::of(&[0.3, 8.], (2000., 800.), 100., 80., 40.);
        assert_eq!(layout.widths, [100. + 2. * INSET, 100. * WIDEST + 2. * INSET]);
    }
}
