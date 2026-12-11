//! Moving tabs and pages between Lyfe PDF windows.
//!
//! Every window is a process of its own. Each one writes where it sits on the screen to a small
//! file in a shared folder, and watches an inbox folder of its own. A tab or pages dropped
//! outside the window go to the Lyfe PDF window under the pointer (the one focused last where
//! windows overlap) through its inbox; a tab, or pages, dropped anywhere else open in a new
//! window. Pages are copied: the document they came from keeps them.
//!
//! While pages are dragged over another window, the dragging window writes where the pointer is
//! to that window's hover file. The window under the pointer shows the drag as files hovering at
//! that spot, so its page thumbnails mark the gap the pages would go in, as they do for a drag
//! within the window, and the pages go in at that gap when they are let go.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use craft::ui::contract::ListDrag;
use serde::{Deserialize, Serialize};

use crate::PdfCraftApp;
use crate::chrome::doc_tabs::StripTab;

/// What one window asks another to do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum Message {
    /// Open the PDF at `file` as a tab named `name`. `path` is where the document is saved (`None`: never saved);
    /// `unsaved`: `file` is a copy holding changes not yet saved there.
    Open { file: PathBuf, name: String, path: Option<String>, unsaved: bool },
    /// Insert copies of the pages of the PDF at `file`, dragged from the document `name`.
    Pages { file: PathBuf, name: String },
}

/// Pages dragged from window `from` over this one: the pointer on the screen (physical pixels) and how many pages.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Hover {
    from: u32,
    x: f32,
    y: f32,
    pages: usize,
}

/// Another window as its record says: its id (process id), its inside in physical pixels
/// (left, top, right, bottom) and when it was last focused.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Record {
    pid: u32,
    rect: [f32; 4],
    focused: u64,
}

impl Record {
    fn parse(pid: u32, text: &str) -> Option<Self> {
        let n: Vec<f64> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
        let [l, t, r, b, focused] = n[..] else { return None };
        Some(Self { pid, rect: [l as f32, t as f32, r as f32, b as f32], focused: focused as u64 })
    }

    fn contains(&self, at: egui::Pos2) -> bool {
        let [l, t, r, b] = self.rect;
        (l..r).contains(&at.x) && (t..b).contains(&at.y)
    }
}

/// A record older than this belongs to a window that is gone (it closed without tidying up).
const STALE: Duration = Duration::from_secs(5);
/// How often a window says it's still there, and looks in its inbox.
const BEAT: Duration = Duration::from_millis(1000);
/// Short, so the gap marked under a drag from another window keeps up with the pointer.
const POLL: Duration = Duration::from_millis(40);
/// How long after a drag from another window leaves this one the gap it marked still says where its pages go.
const GAP_KEPT: Duration = Duration::from_secs(2);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn unique() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

/// Writes `bytes` to `path` whole: to a temporary name first, then renamed, so a reader never
/// sees half a file.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// This window's link to the others.
pub(crate) struct WindowLink {
    dir: PathBuf,
    pid: u32,
    /// This window's record line, `None` while it is minimized; the watcher writes it each beat.
    record: Arc<Mutex<Option<String>>>,
    arrived: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    focused: bool,
    focused_at: u64,
    /// A drag of pages from another window, over this one, as the watcher last read it.
    hover: Arc<Mutex<Option<Hover>>>,
    /// The window this one last told about its drag, and what it said.
    hover_sent: Option<(u32, Hover)>,
    /// Whether this frame's input, and the last frame's, showed another window's drag as hovering files.
    injected: bool,
    injected_before: bool,
    /// The gap the page thumbnails marked under the other window's drag (none: not over them), in which document, and when.
    gap: Option<(pdfcraft_engine::DocId, Option<usize>, Instant)>,
}

impl WindowLink {
    /// The folder the windows share.
    pub(crate) fn default_dir() -> PathBuf {
        std::env::temp_dir().join("Lyfe PDF windows")
    }

    /// Joins the windows in `dir`; `wake` asks for a frame when something arrives in the inbox.
    pub(crate) fn start(dir: PathBuf, pid: u32, wake: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir.join(format!("{pid}.inbox")))?;
        std::fs::create_dir_all(dir.join("files"))?;
        tidy(&dir);
        let record = Arc::new(Mutex::new(None::<String>));
        let arrived = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let hover = Arc::new(Mutex::new(None::<Hover>));
        let watcher = {
            let (dir, record, arrived, stop, hover) = (dir.clone(), record.clone(), arrived.clone(), stop.clone(), hover.clone());
            move || {
                let inbox = dir.join(format!("{pid}.inbox"));
                let mut beat = std::time::Instant::now() - BEAT;
                while !stop.load(Ordering::Relaxed) {
                    if beat.elapsed() >= BEAT {
                        beat = std::time::Instant::now();
                        let line = record.lock().map(|r| r.clone()).unwrap_or(None);
                        write_record(&dir, pid, line.as_deref());
                    }
                    let waiting = std::fs::read_dir(&inbox)
                        .map(|entries| entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "msg")))
                        .unwrap_or(false);
                    if waiting && !arrived.swap(true, Ordering::AcqRel) {
                        wake();
                    }
                    let seen = read_hover(&dir, pid);
                    let moved = hover.lock().map(|mut held| (*held != seen).then(|| *held = seen).is_some()).unwrap_or(false);
                    if moved {
                        wake();
                    }
                    std::thread::sleep(POLL);
                }
            }
        };
        std::thread::Builder::new().name("window-link".into()).spawn(watcher)?;
        Ok(Self {
            dir,
            pid,
            record,
            arrived,
            stop,
            focused: false,
            focused_at: now_ms(),
            hover,
            hover_sent: None,
            injected: false,
            injected_before: false,
            gap: None,
        })
    }

    /// Notes where this window is and whether it has the focus.
    pub(crate) fn frame(&mut self, ctx: &egui::Context) {
        let (focused, minimized, inner) = ctx.input(|i| (i.focused, i.viewport().minimized.unwrap_or(false), i.viewport().inner_rect));
        if focused && !self.focused {
            self.focused_at = now_ms();
        }
        self.focused = focused;
        let ppp = ctx.pixels_per_point();
        let line = inner.filter(|_| !minimized).map(|r| {
            let r = r * ppp;
            format!("{} {} {} {} {}", r.min.x, r.min.y, r.max.x, r.max.y, self.focused_at)
        });
        let changed = self.record.lock().map(|mut held| (*held != line).then(|| *held = line.clone()).is_some()).unwrap_or(false);
        if changed {
            write_record(&self.dir, self.pid, line.as_deref());
        }
    }

    /// The messages waiting in the inbox, oldest first.
    pub(crate) fn take_messages(&mut self) -> Vec<Message> {
        if !self.arrived.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        read_inbox(&self.dir.join(format!("{}.inbox", self.pid)))
    }

    /// The other Lyfe PDF window at `at` (physical screen pixels), if any.
    pub(crate) fn window_at(&self, at: egui::Pos2) -> Option<u32> {
        window_at(&self.dir, self.pid, at)
    }

    /// Puts `message` in window `pid`'s inbox.
    pub(crate) fn send(&self, pid: u32, message: &Message) -> std::io::Result<()> {
        send(&self.dir, pid, message)
    }

    /// Keeps `bytes` in the shared folder for a message to name.
    pub(crate) fn stash(&self, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let path = self.dir.join("files").join(format!("{}.pdf", unique()));
        write_whole(&path, bytes)?;
        Ok(path)
    }

    /// Pages dragged from another window, over this one now.
    fn hover(&self) -> Option<Hover> {
        self.hover.lock().map(|h| *h).unwrap_or(None)
    }

    /// Whether this window is showing another window's drag of pages.
    pub(crate) fn showing_drag(&self) -> bool {
        self.injected
    }

    /// Tells window `target` this window's drag is over it at `hover` (`None`: over no other window, or ended).
    fn send_hover(&mut self, target: Option<(u32, Hover)>) {
        if self.hover_sent == target {
            return;
        }
        if let Some((old, _)) = self.hover_sent
            && target.is_none_or(|(pid, _)| pid != old)
        {
            let _ = std::fs::remove_file(self.dir.join(format!("{old}.hover")));
        }
        if let Some((pid, hover)) = target
            && let Ok(text) = serde_json::to_string(&hover)
            && let Err(e) = write_whole(&self.dir.join(format!("{pid}.hover")), text.as_bytes())
        {
            log::debug!("window link: couldn't tell window {pid} about the drag: {e}");
        }
        self.hover_sent = target;
    }

    /// Starts a new Lyfe PDF window opening `files`; returns its id.
    pub(crate) fn new_window(&self, files: &[&str]) -> std::io::Result<u32> {
        let exe = std::env::current_exe()?;
        let child = std::process::Command::new(exe).arg("--new-window").args(files).spawn()?;
        Ok(child.id())
    }
}

impl Drop for WindowLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.send_hover(None);
        let _ = std::fs::remove_file(self.dir.join(format!("{}.win", self.pid)));
    }
}

fn write_record(dir: &Path, pid: u32, line: Option<&str>) {
    let path = dir.join(format!("{pid}.win"));
    let result = match line {
        Some(line) => write_whole(&path, line.as_bytes()),
        None => std::fs::remove_file(&path).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    if let Err(e) = result {
        log::debug!("window link: couldn't write {}: {e}", path.display());
    }
}

/// The drag from another window over window `pid`, while the window it comes from is still there.
fn read_hover(dir: &Path, pid: u32) -> Option<Hover> {
    let hover: Hover = serde_json::from_str(&std::fs::read_to_string(dir.join(format!("{pid}.hover"))).ok()?).ok()?;
    let from = std::fs::metadata(dir.join(format!("{}.win", hover.from))).and_then(|m| m.modified()).ok()?;
    from.elapsed().is_ok_and(|age| age < STALE).then_some(hover)
}

fn read_inbox(inbox: &Path) -> Vec<Message> {
    let Ok(entries) = std::fs::read_dir(inbox) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "msg")).collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok();
            let _ = std::fs::remove_file(&path);
            serde_json::from_str(&text?).ok()
        })
        .collect()
}

fn send(dir: &Path, pid: u32, message: &Message) -> std::io::Result<()> {
    let inbox = dir.join(format!("{pid}.inbox"));
    std::fs::create_dir_all(&inbox)?;
    let text = serde_json::to_string(message).map_err(std::io::Error::other)?;
    write_whole(&inbox.join(format!("{}.msg", unique())), text.as_bytes())
}

/// The live window other than `me` whose record contains `at`, the one focused last when several do.
fn window_at(dir: &Path, me: u32, at: egui::Pos2) -> Option<u32> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "win") {
                return None;
            }
            let pid: u32 = path.file_stem()?.to_str()?.parse().ok()?;
            let fresh = entry.metadata().and_then(|m| m.modified()).ok()?.elapsed().is_ok_and(|age| age < STALE);
            if pid == me || !fresh {
                return None;
            }
            Record::parse(pid, &std::fs::read_to_string(&path).ok()?)
        })
        .filter(|record| record.contains(at))
        .max_by_key(|record| record.focused)
        .map(|record| record.pid)
}

/// Removes what closed windows left: records gone stale, their inboxes, and copies older than a day.
fn tidy(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let old =
        |path: &Path, age: Duration| std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|a| a > age);
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_some_and(|x| x == "win") && old(&path, STALE * 12) {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(files) = std::fs::read_dir(dir.join("files")) {
        for path in files.flatten().map(|e| e.path()) {
            if old(&path, Duration::from_secs(24 * 3600)) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Where `pos` (a point in this window) is on the screen, in physical pixels.
fn screen_point(ctx: &egui::Context, pos: egui::Pos2) -> Option<egui::Pos2> {
    let inner = ctx.input(|i| i.viewport().inner_rect)?;
    Some((inner.min + pos.to_vec2()) * ctx.pixels_per_point())
}

impl PdfCraftApp {
    /// Lets this window trade tabs and pages with the other Lyfe PDF windows.
    pub fn link_windows(&mut self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        match WindowLink::start(WindowLink::default_dir(), std::process::id(), move || ctx.request_repaint()) {
            Ok(link) => self.window_link = Some(link),
            Err(e) => log::warn!("window link off: {e}"),
        }
    }

    /// Each frame: note where the window is, take what other windows sent, and send what was
    /// dropped outside this one.
    pub(crate) fn window_link_frame(&mut self, ctx: &egui::Context) {
        // The gap the page thumbnails marked under another window's drag last frame: where its pages go if let go now.
        let gap = self.active_ids().and_then(|(i, id)| self.views.get(i).map(|v| (id, if v.organize { v.grid_file_gap } else { v.panel_gap })));
        let Some(link) = self.window_link.as_mut() else { return };
        if link.injected_before {
            link.gap = gap.map(|(id, gap)| (id, gap, Instant::now()));
        }
        link.frame(ctx);
        let messages = link.take_messages();
        if !messages.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        for message in messages {
            self.receive(ctx, message);
        }
        self.dropped_outside(ctx);
        self.drag_over_windows(ctx);
    }

    /// The pages this window is dragging, when the drag came from one of its page grids.
    fn dragged_pages(&self, ctx: &egui::Context) -> Option<std::sync::Arc<ListDrag<usize>>> {
        craft::ui::runtime::drag::active::<ListDrag<usize>>(ctx).filter(|pages| {
            self.views.iter().any(|v| {
                pages.list == crate::canvas::organize::pages_panel_grid_id(v) || pages.list == crate::canvas::organize::organize_grid_id(v)
            })
        })
    }

    /// Where a drag held outside this window is on the screen (physical pixels).
    fn held_outside(ctx: &egui::Context) -> Option<egui::Pos2> {
        let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
        pos.filter(|p| down && !ctx.viewport_rect().contains(*p)).and_then(|p| screen_point(ctx, p))
    }

    /// Tells the window under a drag of pages held outside this one where the pointer is, so it can mark the gap.
    fn drag_over_windows(&mut self, ctx: &egui::Context) {
        let count = self.dragged_pages(ctx).map(|pages| pages.keys.len());
        let at = Self::held_outside(ctx);
        let Some(link) = self.window_link.as_mut() else { return };
        let target = match (count, at) {
            (Some(pages), Some(at)) => {
                link.window_at(at).map(|pid| (pid, Hover { from: link.pid, x: at.x.round(), y: at.y.round(), pages }))
            }
            _ => None,
        };
        link.send_hover(target);
    }

    /// Before egui reads the frame's input: another window's drag of pages over this one shows as files hovering at the
    /// pointer, so the page thumbnails mark the gap the pages would go in, as for a drag within the window.
    pub(crate) fn show_drag_from_other_window(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let inner = ctx.input(|i| i.viewport().inner_rect);
        let ppp = ctx.pixels_per_point();
        let Some(link) = self.window_link.as_mut() else { return };
        link.injected_before = link.injected;
        // A real drag of files from the desktop comes first.
        let hover = link.hover().filter(|_| raw.hovered_files.is_empty() && raw.dropped_files.is_empty());
        match (hover, inner) {
            (Some(hover), Some(inner)) => {
                let at = egui::pos2(hover.x / ppp, hover.y / ppp) - inner.min.to_vec2();
                let name = if hover.pages == 1 { "page.pdf".to_owned() } else { format!("{} pages.pdf", hover.pages) };
                raw.hovered_files = vec![egui::HoveredFile { path: Some(PathBuf::from(name)), mime: "application/pdf".into() }];
                raw.events.push(egui::Event::PointerMoved(at));
                link.injected = true;
            }
            _ => {
                if link.injected {
                    raw.events.push(egui::Event::PointerGone);
                }
                link.injected = false;
            }
        }
    }

    /// At the end of the frame: past this window's edge a drag of pages copies them (to the window there, or a new one)
    /// and a tab moves, so the pointer says so rather than "can't drop here".
    pub(crate) fn window_link_cursor(&self, ctx: &egui::Context) {
        use craft::behavior::{Cursor, CursorIcon, CursorPriority};
        if self.window_link.is_none() || Self::held_outside(ctx).is_none() {
            return;
        }
        let icon = if self.dragged_pages(ctx).is_some() {
            CursorIcon::Copy
        } else if craft::ui::runtime::drag::active::<ListDrag<StripTab>>(ctx).is_some() {
            CursorIcon::Grabbing
        } else {
            return;
        };
        // Above the drag's own cursor, which has no target outside the window.
        craft::ui::runtime::cursor::request(ctx, Cursor::System(icon), CursorPriority::Hidden);
    }

    /// A tab or pages let go outside the window, this frame.
    fn dropped_outside(&mut self, ctx: &egui::Context) {
        let (released, pos) = ctx.input(|i| (i.pointer.primary_released(), i.pointer.latest_pos()));
        let Some(pos) = pos.filter(|p| released && !ctx.viewport_rect().contains(*p)) else { return };
        let Some(screen) = screen_point(ctx, pos) else { return };
        if let Some(tabs) = craft::ui::runtime::drag::active::<ListDrag<StripTab>>(ctx) {
            for tab in &tabs.keys {
                if let StripTab::View(key) = tab {
                    self.tab_out(ctx, *key, screen);
                }
            }
        } else if let Some(pages) = self.dragged_pages(ctx) {
            let from = self.views.iter().position(|v| {
                pages.list == crate::canvas::organize::pages_panel_grid_id(v) || pages.list == crate::canvas::organize::organize_grid_id(v)
            });
            if let Some(index) = from {
                self.pages_out(index, &pages.keys, screen);
            }
        }
    }

    /// Tab `key` dropped at `screen`: it goes to the window there, or to a new one, and leaves this window.
    fn tab_out(&mut self, ctx: &egui::Context, key: u64, screen: egui::Pos2) {
        let Some(index) = self.tab_with_key(key) else { return };
        let Some(target) = self.window_link.as_ref().map(|link| link.window_at(screen)) else { return };
        // A window's only tab dropped on no other window: it is already in a window of its own.
        if target.is_none() && self.views.len() <= 1 {
            return;
        }
        if self.active == Some(index) && !self.commit_form_typing(ctx) {
            return;
        }
        let Some(link) = self.window_link.as_ref() else { return };
        let id = self.views[index].id;
        let Some(doc) = self.session.get(id) else { return };
        let (name, path) = (doc.name.clone(), doc.path.clone());
        let saved = path.clone().filter(|_| !doc.dirty);
        let sent = match (target, saved) {
            // Saved as it is: the other window opens the file itself.
            (None, Some(path)) => link.new_window(&[&path]).map(|_| ()),
            (Some(pid), Some(path)) => link.send(pid, &Message::Open { file: PathBuf::from(&path), name, path: Some(path), unsaved: false }),
            // Changes not saved yet go along as a copy, still unsaved.
            (target, None) => {
                self.session.save_bytes(id).map_err(|e| std::io::Error::other(e.to_string())).and_then(|bytes| link.stash(&bytes)).and_then(|file| {
                    let pid = match target {
                        Some(pid) => pid,
                        None => link.new_window(&[])?,
                    };
                    link.send(pid, &Message::Open { file, name, path, unsaved: true })
                })
            }
        };
        match sent {
            Ok(()) => self.close_tab(index),
            Err(e) => self.notify_fmt("Couldn't move the tab to another window: {e}", &[("e", &e.to_string())]),
        }
    }

    /// Pages of tab `index` dropped at `screen`: copies go to the window there, or open in a new one.
    fn pages_out(&mut self, index: usize, pages: &[usize], screen: egui::Pos2) {
        let Some(link) = self.window_link.as_ref() else { return };
        let Some(view) = self.views.get(index) else { return };
        let Some(doc) = self.session.get(view.id) else { return };
        let mut pages = pages.to_vec();
        pages.sort_unstable();
        pages.dedup();
        if pages.is_empty() {
            return;
        }
        let name = doc.name.clone();
        let target = link.window_at(screen);
        let sent = self.session.extract(view.id, &pages).map_err(|e| std::io::Error::other(e.to_string())).and_then(|bytes| {
            let file = link.stash(&bytes)?;
            match target {
                Some(pid) => link.send(pid, &Message::Pages { file, name }),
                None => {
                    let pid = link.new_window(&[])?;
                    let stem = Path::new(&name).file_stem().map_or_else(|| name.clone(), |s| s.to_string_lossy().into_owned());
                    let name = crate::i18n::fmt(tl!("{name} pages.pdf"), &[("name", &stem)]);
                    link.send(pid, &Message::Open { file, name, path: None, unsaved: true })
                }
            }
        });
        let what = if pages.len() == 1 { tl!("1 page").to_string() } else { crate::i18n::fmt(tl!("{n} pages"), &[("n", &pages.len().to_string())]) };
        match sent {
            Ok(()) => self.notify_fmt("Copied {what} to another window", &[("what", &what)]),
            Err(e) => self.notify_fmt("Couldn't copy the pages to another window: {e}", &[("e", &e.to_string())]),
        }
    }

    /// Does what another window asked.
    fn receive(&mut self, ctx: &egui::Context, message: Message) {
        match message {
            Message::Open { file, path: Some(path), unsaved: false, .. } if file == Path::new(&path) => {
                self.open_path(&path);
            }
            Message::Open { file, name, path, .. } => self.open_moved(&file, name, path),
            Message::Pages { file, name } => {
                let bytes = std::fs::read(&file);
                let _ = std::fs::remove_file(&file);
                let bytes = match bytes {
                    Ok(bytes) => bytes,
                    Err(e) => return self.notify_fmt("Couldn't read the pages: {e}", &[("e", &e.to_string())]),
                };
                let Some((i, id)) = self.active_ids() else {
                    // No document here: the pages open as one.
                    let _ = self.open_bytes(ctx, &name, None, bytes);
                    return;
                };
                let before = self.session.get(id).map_or(0, |d| d.info.pages.len());
                // At the gap the thumbnails marked under the drag; let go anywhere else, after the page showing.
                let marked = self.window_link.as_mut().and_then(|link| link.gap.take());
                let at = match marked {
                    Some((doc, Some(gap), when)) if doc == id && when.elapsed() < GAP_KEPT => gap.min(before),
                    _ => (self.views[i].current() + 1).min(before),
                };
                let edit = pdfcraft_engine::Edit::InsertPagesFrom {
                    name: name.clone(),
                    bytes: Arc::new(bytes),
                    pages: None,
                    at,
                    field_conflicts: pdfcraft_engine::FieldConflicts::Rename,
                };
                if self.apply_edit(ctx, edit) {
                    let after = self.session.get(id).map_or(before, |d| d.info.pages.len());
                    self.views[i].select_pages(&(at..at + after.saturating_sub(before)).collect::<Vec<_>>());
                    self.views[i].go_to_page(at);
                }
            }
        }
    }

    /// Opens the copy at `file` of a document moved here, unsaved, to be saved at `path`.
    fn open_moved(&mut self, file: &Path, name: String, path: Option<String>) {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) => return self.notify_fmt("Couldn't open {name}: {e}", &[("name", &name), ("e", &e.to_string())]),
        };
        self.startup_superseded = true;
        let entry = craft::platform::autosave::RecoveryEntry {
            key: format!("moved-{}", unique()),
            meta: craft::platform::autosave::RecoveryMeta {
                name: name.clone(),
                original: path.map(PathBuf::from),
                extension: "pdf".into(),
                revision: 0,
                protected: false,
            },
            saved: SystemTime::now(),
            path: file.to_path_buf(),
        };
        self.schedule_open(crate::OpenRequest {
            name,
            path: None,
            stamp: None,
            input: crate::open_worker::Input::Bytes(Arc::new(bytes)),
            password: None,
            activate: true,
            after_open: None,
            recovered: Some(entry),
            then: None,
            priority: craft::host::queue::Priority::VISIBLE,
            target_group: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lyfe-pdf-window-link-{name}-{}", unique()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_drop_goes_to_the_window_under_the_pointer_focused_last() {
        let dir = folder("under");
        write_record(&dir, 10, Some("0 0 800 600 100"));
        write_record(&dir, 11, Some("400 300 1200 900 200"));
        write_record(&dir, 12, Some("2000 0 2800 600 300"));
        assert_eq!(window_at(&dir, 1, egui::pos2(100.0, 100.0)), Some(10));
        assert_eq!(window_at(&dir, 1, egui::pos2(500.0, 400.0)), Some(11), "both are there: the one focused last is on top");
        assert_eq!(window_at(&dir, 1, egui::pos2(1500.0, 100.0)), None, "the desktop");
        assert_eq!(window_at(&dir, 11, egui::pos2(500.0, 400.0)), Some(10), "never the window the drag came from");
        write_record(&dir, 10, None);
        assert_eq!(window_at(&dir, 1, egui::pos2(100.0, 100.0)), None, "a minimized window takes nothing");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_drag_over_a_window_reaches_it_only_while_the_dragging_window_lives() {
        let dir = folder("hover");
        let hover = Hover { from: 20, x: 500.0, y: 400.0, pages: 2 };
        write_whole(&dir.join("21.hover"), serde_json::to_string(&hover).unwrap().as_bytes()).unwrap();
        assert_eq!(read_hover(&dir, 21), None, "no record of the dragging window: it is gone");
        write_record(&dir, 20, Some("0 0 800 600 100"));
        assert_eq!(read_hover(&dir, 21), Some(hover));
        assert_eq!(read_hover(&dir, 22), None, "only the window under the pointer is told");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn messages_arrive_whole_and_in_order() {
        let dir = folder("inbox");
        let first = Message::Pages { file: dir.join("a.pdf"), name: "a.pdf".into() };
        let second = Message::Open { file: dir.join("b.pdf"), name: "b.pdf".into(), path: Some("C:/b.pdf".into()), unsaved: true };
        send(&dir, 7, &first).unwrap();
        send(&dir, 7, &second).unwrap();
        let inbox = dir.join("7.inbox");
        assert_eq!(read_inbox(&inbox), vec![first, second]);
        assert!(read_inbox(&inbox).is_empty(), "each message is taken once");
        let _ = std::fs::remove_dir_all(dir);
    }
}
