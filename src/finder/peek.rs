//! F2's own preview (Space): the file picked, shown at once over the files,
//! following the selection as it moves, for what F2 draws itself: images
//! (any ImageIO reads, HEIC and camera raw too), text and code, PDFs,
//! folders, and anything else as its icon, large. Video, audio and Office or
//! iWork documents go to macOS's Quick Look, as before (and the rest can,
//! from the preview). Each is read off the main thread, the ones on either
//! side too, and the last few are kept, while it's up and a little after.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::*;

use super::Finder;
use super::chrome::TOOLBAR_HEIGHT;
use super::items::file_image;
use crate::icons;
use crate::listing::{Entry, human_size};
use crate::macos;
use crate::style::{SEMIBOLD, glass, symbol};

/// How a kind of file is shown.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kind {
    Image,
    Pdf,
    Folder,
    /// Quick Look's to show (video, audio, documents only macOS draws).
    QuickLook,
    /// As text, if it reads as text; else its icon.
    Maybe,
}

const IMAGES: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "heic", "heif", "webp", "avif", "tif", "tiff", "bmp", "ico", "icns", "jp2", "psd", "tga", "exr", "hdr",
    "dng", "cr2", "cr3", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "raf", "srw", "pef", "raw", "3fr", "erf", "kdc", "mos", "mrw", "x3f",
];

/// What macOS draws better: moving pictures and sound, documents with
/// layouts, models, fonts, web pages and vector art as they look.
const QUICK_LOOK: &[&str] = &[
    "mov", "mp4", "m4v", "avi", "mkv", "webm", "mpg", "mpeg", "3gp", "mts", "m2ts", "wmv", "flv", "mp3", "m4a", "m4b", "aac", "wav", "aiff",
    "aif", "flac", "ogg", "opus", "caf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pages", "numbers", "key", "rtf", "rtfd", "odt", "ods",
    "odp", "epub", "usdz", "obj", "stl", "dae", "scn", "reality", "ttf", "otf", "ttc", "woff", "woff2", "html", "htm", "webarchive", "svg",
];

pub(super) fn kind(entry: &Entry) -> Kind {
    if entry.link.is_some() {
        return Kind::QuickLook;
    }
    if entry.is_dir && !entry.is_bundle() {
        return Kind::Folder;
    }
    let ext = entry.path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if IMAGES.contains(&ext.as_str()) {
        Kind::Image
    } else if ext == "pdf" {
        Kind::Pdf
    } else if QUICK_LOOK.contains(&ext.as_str()) {
        Kind::QuickLook
    } else {
        Kind::Maybe
    }
}

/// What a file looks like in the preview, as read.
pub(super) enum Look {
    Image(Arc<RenderImage>),
    /// Its first `TEXT_BYTES`, a line each (`more`: there's more after).
    Text { lines: Vec<String>, more: bool },
    /// Its pages down to `read`, of `count` in all (one that can't be drawn
    /// is left out).
    Pdf { pages: Vec<Arc<RenderImage>>, read: usize, count: usize },
    /// What's in it: how many, and the first of them (folders: true).
    Folder { count: usize, names: Vec<(String, bool)> },
    /// Nothing F2 draws: its icon, large, and Quick Look for more.
    Other,
}

/// How much of a text file is read.
const TEXT_BYTES: usize = 256 << 10;
const TEXT_LINES: usize = 5000;
/// A PDF's pages read at first, how many more at once as it's scrolled to
/// them, and at most. (One's 17 MB, in a big window.)
const PDF_FIRST: usize = 2;
const PDF_MORE: usize = 4;
const PDF_PAGES: usize = 40;
/// Between a PDF's pages, and above and below them.
const PAGE_GAP: f32 = 16.;
/// Looks kept (the last ones seen, and those either side), and what they
/// may take together (a photo's 24 MB, in a big window).
const KEPT: usize = 24;
const KEPT_BYTES: usize = 128 << 20;
/// How long they're kept once the preview's put away (it's often back for
/// the next file, or the same one).
const KEPT_AFTER: Duration = Duration::from_secs(20);

impl Look {
    fn images(&self) -> &[Arc<RenderImage>] {
        match self {
            Look::Image(image) => std::slice::from_ref(image),
            Look::Pdf { pages, .. } => pages,
            _ => &[],
        }
    }

    /// About what it takes in memory.
    fn bytes(&self) -> usize {
        match self {
            Look::Text { lines, .. } => lines.iter().map(|l| l.len() + size_of::<String>()).sum(),
            Look::Folder { names, .. } => names.iter().map(|(n, _)| n.len() + size_of::<(String, bool)>()).sum(),
            _ => self.images().iter().map(|i| i.as_bytes(0).map_or(0, <[u8]>::len)).sum(),
        }
    }
}

/// Read what `path` looks like (`wide`: the room it has, in pixels). Waits:
/// not on the main thread.
pub(super) fn load(path: &Path, kind: Kind, wide: u32) -> Look {
    match kind {
        Kind::Image => macos::image_bitmap(path, wide).map_or(Look::Other, |image| Look::Image(Arc::new(image))),
        Kind::Pdf => match macos::pdf_pages(path, 0, PDF_FIRST, wide.min(1800)) {
            Some((count, pages)) if !pages.is_empty() => Look::Pdf { pages: pages.into_iter().map(Arc::new).collect(), read: PDF_FIRST, count },
            _ => Look::Other,
        },
        Kind::Folder => folder(path),
        Kind::Maybe => text(path).unwrap_or(Look::Other),
        Kind::QuickLook => Look::Other,
    }
}

fn folder(path: &Path) -> Look {
    let mut names: Vec<(String, bool)> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.')).then(|| (name, e.file_type().is_ok_and(|t| t.is_dir())))
        })
        .collect();
    names.sort_by_key(|(name, _)| name.to_lowercase());
    let count = names.len();
    names.truncate(400);
    Look::Folder { count, names }
}

/// A file as text, if that's what it is: no NULs, and next to nothing that
/// isn't UTF-8.
pub(super) fn text(path: &Path) -> Option<Look> {
    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.is_dir() {
        return None;
    }
    let mut bytes = Vec::with_capacity(TEXT_BYTES.min(1 << 16));
    file.by_ref().take(TEXT_BYTES as u64).read_to_end(&mut bytes).ok()?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    let more = file.metadata().is_ok_and(|m| m.len() as usize > bytes.len());
    let text = String::from_utf8_lossy(&bytes);
    // (A character cut off at the end aside.)
    if text.matches('\u{fffd}').count() > 1 + text.len() / 200 {
        return None;
    }
    let lines: Vec<String> = text.lines().take(TEXT_LINES).map(|l| l.replace('\t', "    ")).collect();
    let more = more || text.lines().count() > TEXT_LINES;
    Some(Look::Text { lines, more })
}

/// Text's lines broken to fit `wide` characters (a line too long goes on
/// below, as an editor's soft wrap: after a space, where there's one past
/// halfway).
pub(super) fn wrapped(lines: &[String], wide: usize) -> Vec<SharedString> {
    let wide = wide.max(8);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        let mut start = 0;
        while chars.len() - start > wide {
            let edge = start + wide;
            let cut = (start + wide / 2..edge).rev().find(|&i| chars[i] == ' ').map_or(edge, |i| i + 1);
            out.push(chars[start..cut].iter().collect::<String>().trim_end().to_string().into());
            start = cut;
        }
        out.push(chars[start..].iter().collect::<String>().into());
    }
    out
}

/// The looks read, the newest last, and those being read.
#[derive(Default)]
pub(super) struct Cache {
    looks: HashMap<PathBuf, (i64, Arc<Look>)>,
    order: VecDeque<PathBuf>,
    reading: HashSet<PathBuf>,
    /// The preview's put away: the looks go in a while.
    going: Option<Task<()>>,
}

impl Cache {
    fn get(&self, entry: &Entry) -> Option<Arc<Look>> {
        self.looks.get(&entry.path).filter(|(mtime, _)| *mtime == entry.mtime).map(|(_, look)| look.clone())
    }

    /// Keep a look. Returns the images of the one it had for the file that
    /// aren't this one's too, for the caller to let go of (`icons::free`).
    fn put(&mut self, path: PathBuf, mtime: i64, look: Look) -> Vec<Arc<RenderImage>> {
        let before = self.take(&path);
        let gone = before.into_iter().filter(|i| !look.images().contains(i)).collect();
        self.order.push_back(path.clone());
        self.looks.insert(path, (mtime, Arc::new(look)));
        gone
    }

    fn take(&mut self, path: &Path) -> Vec<Arc<RenderImage>> {
        self.order.retain(|p| p != path);
        self.looks.remove(path).map(|(_, look)| look.images().to_vec()).unwrap_or_default()
    }

    /// Past what may be kept, the oldest go: never the one `shown`, nor
    /// those either side (`near`), which would only be read again. (A PDF
    /// that was read on goes as it's left: it starts again.) Returns their
    /// images, as `put` does.
    fn trim(&mut self, shown: &Path, near: &[PathBuf]) -> Vec<Arc<RenderImage>> {
        let mut gone = Vec::new();
        let read_on = |look: &Look| matches!(look, Look::Pdf { read, .. } if *read > PDF_FIRST);
        let left: Vec<PathBuf> = self.looks.iter().filter(|(p, (_, look))| *p != shown && read_on(look)).map(|(p, _)| p.clone()).collect();
        for path in left {
            gone.extend(self.take(&path));
        }
        let mut bytes: usize = self.looks.values().map(|(_, look)| look.bytes()).sum();
        while bytes > KEPT_BYTES || self.order.len() > KEPT {
            let Some(old) = self.order.iter().find(|p| *p != shown && !near.contains(p)).cloned() else { break };
            bytes -= self.looks.get(&old).map_or(0, |(_, look)| look.bytes());
            gone.extend(self.take(&old));
        }
        gone
    }

    /// Take out every look (the tab's closed, or not the one shown).
    pub(super) fn take_all(&mut self) -> Vec<Arc<RenderImage>> {
        self.order.clear();
        self.looks.drain().flat_map(|(_, (_, look))| look.images().to_vec()).collect()
    }
}

/// The preview, while it's up.
pub(super) struct Peek {
    /// What it shows.
    path: PathBuf,
    /// Text's lines as they fit, and at how many characters.
    lines: Option<(usize, Arc<Vec<SharedString>>)>,
    text_scroll: UniformListScrollHandle,
    scroll: ScrollHandle,
}

impl Peek {
    fn new(path: PathBuf) -> Peek {
        Peek { path, lines: None, text_scroll: UniformListScrollHandle::new(), scroll: ScrollHandle::new() }
    }
}

/// Text in the preview: its size, and a character's width (a monospaced
/// one's is 0.6 of it).
const TEXT_SIZE: f32 = 12.;
const LINE: f32 = 17.;
/// The preview's top (its name, what it is, the buttons), and the card's
/// edges in the window.
const HEADER: f32 = 54.;
const CARD_TOP: f32 = TOOLBAR_HEIGHT + 4.;
const CARD_BOTTOM: f32 = 12.;

impl Finder {
    /// Whether F2 shows what's picked itself (one item, not Quick Look's).
    pub(super) fn peeks_here(&self) -> bool {
        self.selection_paths().len() == 1 && self.selected_entry().is_some_and(|e| kind(e) != Kind::QuickLook)
    }

    pub(super) fn open_peek(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.selected_entry() {
            self.peek = Some(Peek::new(entry.path.clone()));
            cx.notify();
        }
    }

    /// Put the preview away: whether it was up.
    pub(crate) fn close_peek(&mut self, cx: &mut Context<Self>) -> bool {
        let was = self.peek.take().is_some();
        if was {
            cx.notify();
        }
        was
    }

    /// Read what `entry` looks like, if it's not read (or being read),
    /// off the main thread.
    fn fetch_look(&mut self, entry: &Entry, wide: u32, cx: &mut Context<Self>) {
        let kind = kind(entry);
        if kind == Kind::QuickLook || self.peeks.get(entry).is_some() || !self.peeks.reading.insert(entry.path.clone()) {
            return;
        }
        let (path, mtime) = (entry.path.clone(), entry.mtime);
        cx.spawn(async move |this, cx| {
            let look = cx.background_executor().spawn({
                let path = path.clone();
                async move { load(&path, kind, wide) }
            });
            let look = look.await;
            this.update(cx, |this, cx| {
                this.peeks.reading.remove(&path);
                // (Put away meanwhile, or its tab's not the one shown.)
                if this.peek.is_some() && this.shown {
                    icons::free(this.peeks.put(path, mtime, look), cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Read a PDF's next pages, scrolled near its last one read.
    fn fetch_pages(&mut self, entry: &Entry, wide: u32, cx: &mut Context<Self>) {
        let look = self.peeks.get(entry);
        let Some(&Look::Pdf { read: from, .. }) = look.as_deref() else { return };
        let (path, mtime) = (entry.path.clone(), entry.mtime);
        if !self.peeks.reading.insert(path.clone()) {
            return;
        }
        let most = PDF_MORE.min(PDF_PAGES - from);
        cx.spawn(async move |this, cx| {
            let more = cx.background_executor().spawn({
                let path = path.clone();
                async move { macos::pdf_pages(&path, from, most, wide.min(1800)) }
            });
            let more = more.await.map(|(_, pages)| pages).unwrap_or_default();
            this.update(cx, |this, cx| {
                this.peeks.reading.remove(&path);
                // (Still there, and as it was.)
                let before = this.peeks.looks.get(&path).filter(|(at, _)| *at == mtime).map(|(_, look)| look.clone());
                if let Some(Look::Pdf { pages, read, count }) = before.as_deref()
                    && *read == from
                {
                    let pages = pages.iter().cloned().chain(more.into_iter().map(Arc::new)).collect();
                    icons::free(this.peeks.put(path, mtime, Look::Pdf { pages, read: from + most, count: *count }), cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The preview's put away: what it read goes in a while, unless it's
    /// back by then.
    fn forget_looks(&mut self, cx: &mut Context<Self>) {
        if self.peeks.looks.is_empty() || self.peeks.going.is_some() {
            return;
        }
        self.peeks.going = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(KEPT_AFTER).await;
            this.update(cx, |this, cx| {
                if this.peek.is_none() {
                    icons::free(this.peeks.take_all(), cx);
                }
                this.peeks.going = None;
            })
            .ok();
        }));
    }

    /// The preview over the files, if it's up: what's picked, read (and the
    /// items either side read too).
    pub(super) fn render_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(entry) = self.peek.as_ref().and(self.selected_entry()).cloned() else {
            self.peek = None;
            self.forget_looks(cx);
            return None;
        };
        self.peeks.going = None;
        let palette = self.palette;
        let scale = window.scale_factor();
        let card_w = (self.toolbar_width - 32.).max(200.);
        let viewport = window.viewport_size();
        let card_h = (f32::from(viewport.height) - CARD_TOP - CARD_BOTTOM).max(160.);
        let wide = ((card_w.max(card_h) * scale) as u32).clamp(400, 4096);
        let peek = self.peek.as_mut()?;
        if peek.path != entry.path {
            *peek = Peek::new(entry.path.clone());
        }
        let near: Vec<Entry> = self.selected.into_iter().flat_map(|ix| [ix + 1, ix.wrapping_sub(1)]).filter_map(|ix| self.rows.get(ix).cloned()).collect();
        let near_paths: Vec<PathBuf> = near.iter().map(|e| e.path.clone()).collect();
        icons::free(self.peeks.trim(&entry.path, &near_paths), cx);
        self.fetch_look(&entry, wide, cx);
        for near in &near {
            self.fetch_look(near, wide, cx);
        }
        let look = self.peeks.get(&entry);
        let kind = kind(&entry);
        // (Text: its lines, as they fit the card now.)
        if let Some(Look::Text { lines, .. }) = look.as_deref() {
            let fits = ((card_w - 40.) / (TEXT_SIZE * 0.6)).floor() as usize;
            let peek = self.peek.as_mut()?;
            if peek.lines.as_ref().is_none_or(|(at, _)| *at != fits) {
                peek.lines = Some((fits, Arc::new(wrapped(lines, fits))));
            }
        }
        let header = self.peek_header(&entry, kind, window, cx);
        let body = match look.as_deref() {
            None => self.peek_icon(&entry, "", window, cx),
            Some(Look::Image(image)) => {
                // (Fitted here: GPUI sizes an image by its width alone.
                // Never bigger than it is.)
                let pixels = image.size(0);
                let (iw, ih) = (pixels.width.0 as f32 / scale, pixels.height.0 as f32 / scale);
                let (room_w, room_h) = (card_w - 24., card_h - HEADER - 24.);
                let fit = (room_w / iw.max(1.)).min(room_h / ih.max(1.)).min(1.);
                div().size_full().flex().items_center().justify_center().child(img(image.clone()).w(px(iw * fit)).h(px(ih * fit))).into_any_element()
            }
            Some(Look::Text { more, .. }) => {
                let lines = self.peek.as_ref().and_then(|p| p.lines.as_ref()).map(|(_, l)| l.clone()).unwrap_or_default();
                let scroll = self.peek.as_ref().map(|p| p.text_scroll.clone())?;
                let n = lines.len();
                let shown = lines.clone();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(
                        uniform_list("peek-text", n, move |range: Range<usize>, _, _| {
                            range.map(|i| div().h(px(LINE)).whitespace_nowrap().child(shown[i].clone()).into_any_element()).collect()
                        })
                        .track_scroll(&scroll)
                        .flex_1()
                        .px_5()
                        .py_3()
                        .font_family("Menlo")
                        .text_size(px(TEXT_SIZE))
                        .text_color(palette.label),
                    )
                    .when(*more, |d| {
                        d.child(div().px_5().py_1().border_t_1().border_color(palette.separator).text_size(px(11.)).text_color(palette.tertiary).child("The rest of it isn't shown here: Open shows all of it"))
                    })
                    .into_any_element()
            }
            Some(Look::Pdf { pages, read, count }) => {
                let scroll = self.peek.as_ref().map(|p| p.scroll.clone())?;
                let page_w = card_w - 48.;
                // (Its next pages are read as it's scrolled to within two
                // screens of its end; and those more than one from what's
                // in view aren't drawn: that would put them on the GPU too.)
                let room = card_h - HEADER;
                let (top, mut y) = (-f32::from(scroll.offset().y), PAGE_GAP);
                let pages: Vec<AnyElement> = pages
                    .iter()
                    .map(|page| {
                        let size = page.size(0);
                        let h = page_w * size.height.0 as f32 / size.width.0.max(1) as f32;
                        let near = y + h > top - room && y < top + 2. * room;
                        y += h + PAGE_GAP;
                        let page = near.then(|| img(page.clone()).w(px(page_w)).h(px(h)).rounded_sm().shadow_sm());
                        div().w(px(page_w)).h(px(h)).flex_shrink_0().children(page).into_any_element()
                    })
                    .collect();
                let more = *read < (*count).min(PDF_PAGES);
                if more && y < top + 3. * room {
                    self.fetch_pages(&entry, wide, cx);
                }
                let shown = pages.len();
                div()
                    .id("peek-pdf")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .px_6()
                    .py(px(PAGE_GAP))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(PAGE_GAP))
                    .children(pages)
                    .when(*count > shown && !more, |d| {
                        d.child(div().pb_2().text_size(px(11.)).text_color(palette.tertiary).child(format!("{shown} of {count} pages shown: Open shows all of it")))
                    })
                    .into_any_element()
            }
            Some(Look::Folder { count, names }) => {
                let rows: Vec<AnyElement> = names
                    .iter()
                    .map(|(name, is_dir)| {
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .py(px(3.))
                            .text_size(px(12.))
                            .child(symbol(if *is_dir { "folder.fill" } else { "doc" }, 12., SEMIBOLD, if *is_dir { palette.accent } else { palette.secondary }, window))
                            .child(div().truncate().child(name.clone()))
                            .into_any_element()
                    })
                    .collect();
                let about = match count {
                    0 => "Empty".to_string(),
                    1 => "1 item".to_string(),
                    n => format!("{n} items"),
                };
                let more = count.saturating_sub(names.len());
                div()
                    .size_full()
                    .flex()
                    .child(div().w(px(220.)).flex_shrink_0().flex().flex_col().items_center().justify_center().gap_2().child(self.peek_big_icon(&entry, 128., window)).child(div().text_color(palette.secondary).child(about)))
                    .child(
                        div()
                            .id("peek-folder")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .py_4()
                            .pr_4()
                            .children(rows)
                            .when(more > 0, |d| d.child(div().pt_1().text_size(px(11.)).text_color(palette.tertiary).child(format!("and {more} more")))),
                    )
                    .into_any_element()
            }
            Some(Look::Other) => {
                let note = if kind == Kind::QuickLook { "Quick Look shows this one" } else { "No preview of this one here: Quick Look may have one" };
                self.peek_icon(&entry, note, window, cx)
            }
        };
        Some(
            div()
                .id("peek")
                .absolute()
                .top(px(CARD_TOP))
                .left(px(16.))
                .right(px(16.))
                .bottom(px(CARD_BOTTOM))
                .occlude()
                .flex()
                .flex_col()
                .rounded(px(14.))
                .bg(palette.background)
                .border_1()
                .border_color(palette.glass_border)
                .shadow_2xl()
                .overflow_hidden()
                .child(header)
                // (Pinned to the room left: what's in it sized to that, an
                // image fitted, not running off the bottom.)
                .child(div().flex_1().min_h_0().relative().child(div().absolute().inset_0().child(body)))
                .into_any_element(),
        )
    }

    /// The preview's top: the item, what it is, Open, Quick Look, close.
    fn peek_header(&mut self, entry: &Entry, kind: Kind, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let icon_px = (18. * window.scale_factor()).round() as u32;
        let shown = self.icons.get(entry, icon_px);
        let size = match (entry.is_dir, self.sizes.get(&entry.path)) {
            (true, Some(bytes)) => human_size(*bytes).into(),
            _ => entry.size_label(),
        };
        let about = [entry.kind_label(), size, entry.mtime_label()].into_iter().filter(|s| !s.is_empty() && s.as_ref() != "--").collect::<Vec<_>>().join(" · ");
        let button = |id: &'static str, label: &'static str| glass(26., &palette).id(id).px_3().text_size(px(12.)).child(label);
        let (open, look) = (entry.clone(), entry.path.clone());
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(palette.separator)
            .child(file_image(shown, entry, 18., palette.accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().font_weight(FontWeight::SEMIBOLD).truncate().child(entry.name.clone()))
                    .child(div().text_size(px(11.)).text_color(palette.secondary).truncate().child(about)),
            )
            .when(kind != Kind::Folder, |d| {
                d.child(button("peek-quick-look", "Quick Look").on_click(cx.listener(move |this, _, _, cx| {
                    this.peek = None;
                    this.ql_shown = vec![look.clone()];
                    let paths = vec![look.clone()];
                    cx.spawn(async move |_, _| macos::quicklook_show(&paths, 0)).detach();
                    cx.notify();
                })))
            })
            .child(button("peek-open", "Open").on_click(cx.listener(move |this, _, window, cx| {
                this.peek = None;
                this.open_entries(vec![open.clone()], window, cx);
            })))
            .child(
                div()
                    .id("peek-close")
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .hover(|d| d.bg(palette.glass_selected))
                    .child(symbol("xmark", 11., SEMIBOLD, palette.secondary, window))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_peek(cx);
                    })),
            )
            .into_any_element()
    }

    /// A big icon (a thumbnail where there is one).
    fn peek_big_icon(&mut self, entry: &Entry, size: f32, window: &mut Window) -> AnyElement {
        let shown = self.icons.get(entry, (size * window.scale_factor()).round() as u32);
        file_image(shown, entry, size, self.palette.accent)
    }

    /// What there's no drawing of: its icon, large, and a word on it.
    fn peek_icon(&mut self, entry: &Entry, note: &'static str, window: &mut Window, _: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(self.peek_big_icon(entry, 256., window))
            .when(!note.is_empty(), |d| d.child(div().text_size(px(12.)).text_color(palette.tertiary).child(note)))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, Cache, KEPT, Look, PDF_FIRST, PathBuf, RenderImage, text, wrapped};

    #[test]
    fn long_lines_go_on_below() {
        let lines = vec!["short".to_string(), "abcdefghij".to_string(), "héllo wörld".to_string(), "".to_string()];
        let out: Vec<String> = wrapped(&lines, 8).into_iter().map(|s| s.to_string()).collect();
        assert_eq!(out, ["short", "abcdefgh", "ij", "héllo", "wörld", ""], "after a space where there's one; else where it fits");
    }

    #[test]
    fn looks_kept_to_a_budget() {
        // (Images of `mb` megabytes.)
        let image = |mb: u32| Arc::new(RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(512, 512 * mb))]));
        let path = |name: &str| PathBuf::from(name);
        let mut cache = Cache::default();
        for name in ["a", "b", "c", "d"] {
            assert!(cache.put(path(name), 1, Look::Image(image(40))).is_empty());
        }
        // 160 MB: the oldest goes, unless it's shown or beside what is.
        assert!(cache.trim(&path("a"), &[path("b"), path("c"), path("d")]).is_empty());
        assert_eq!(cache.trim(&path("a"), &[path("b")]).len(), 1);
        assert!(!cache.looks.contains_key(&path("c")), "the oldest of the others");
        assert!(cache.trim(&path("a"), &[path("b")]).is_empty(), "and no more than has to");

        // Read again: what it had goes, but for the pages it still has.
        let pages: Vec<_> = (0..PDF_FIRST).map(|_| image(1)).collect();
        assert_eq!(cache.put(path("a"), 2, Look::Pdf { pages: pages.clone(), read: 2, count: 9 }).len(), 1);
        let more: Vec<_> = pages.iter().cloned().chain([image(1)]).collect();
        assert!(cache.put(path("a"), 2, Look::Pdf { pages: more, read: 3, count: 9 }).is_empty());
        assert_eq!(cache.order.iter().filter(|p| **p == path("a")).count(), 1);

        // A PDF that was read on is kept while it's shown, not after.
        assert!(cache.trim(&path("a"), &[path("b")]).is_empty());
        assert_eq!(cache.trim(&path("b"), &[path("a")]).len(), 3);
        assert_eq!(cache.take_all().len(), 2);
        assert!(cache.looks.is_empty() && cache.order.is_empty());

        // Small ones: so many.
        for i in 0..40 {
            cache.put(path(&i.to_string()), 1, Look::Other);
        }
        cache.trim(&path("39"), &[path("38"), path("0")]);
        assert_eq!(cache.looks.len(), KEPT);
        assert!(cache.looks.contains_key(&path("0")) && !cache.looks.contains_key(&path("1")));
    }

    #[test]
    fn text_or_not() {
        let dir = std::env::temp_dir().join(format!("f2-peek-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (code, binary) = (dir.join("main"), dir.join("blob"));
        std::fs::write(&code, "fn main() {\n\tprintln!(\"hi\");\n}\n").unwrap();
        std::fs::write(&binary, [0u8, 159, 146, 150, 0, 1, 2]).unwrap();
        let read = text(&code);
        let not = text(&binary);
        std::fs::remove_dir_all(&dir).unwrap();
        match read {
            Some(Look::Text { lines, more }) => {
                assert_eq!(lines, ["fn main() {", "    println!(\"hi\");", "}"]);
                assert!(!more);
            }
            _ => panic!("read as text"),
        }
        assert!(not.is_none(), "a binary isn't text");
    }
}
