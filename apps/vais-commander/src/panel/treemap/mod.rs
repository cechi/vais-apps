//! The treemap view of a panel (`Ctrl+F5`), like WinDirStat or
//! SpaceSniffer: the directory's whole tree as nested rectangles whose area
//! is the space they take. Directories are boxes with their name and size in
//! a header, files are tiles coloured by extension (the ten that take the
//! most space get colours of their own, in the legend).
//!
//! The tree is read once in the background ([`scan`]) and drawn as it
//! grows, a few times a second; going into one of
//! its directories (a double click, or the panel's own navigation) shows
//! that part without reading it again, and `Ctrl+R` reads it afresh. When
//! the panel's listing refreshes (files deleted or written), the shown
//! directory's files are brought in line with it.

mod scan;
mod squarify;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::fs::Entry;
use crate::fs::format::human_size;
use crate::platform;
use crate::ui::{h_flex, v_flex};
use crate::vfs::Location;
use scan::{Node, Progress};
use squarify::{Rect, squarify};

pub enum TreemapEvent {
    /// A click: put the panel's cursor on this entry of its directory.
    Select(Location),
    /// A double click: show `dir`, with the cursor on `select`.
    Open {
        dir: Location,
        select: Option<Location>,
    },
}

/// How many extensions get a colour of their own.
const COLORED_EXTENSIONS: usize = 10;
/// Beyond this many tiles the layout stops going deeper (a huge tree in a
/// big window would otherwise cost every frame).
const MAX_TILES: usize = 150_000;
/// How often the progress of a scan is shown.
const PROGRESS_TICK: Duration = Duration::from_millis(250);

/// A scan's tree: finished, or what a running scan found so far.
struct Scanned {
    root: PathBuf,
    node: Node,
    /// The extensions with colours of their own, by colour (see
    /// [`keep_colours`]).
    extensions: Vec<String>,
    /// The whole tree, not a snapshot of a scan still running.
    complete: bool,
}

/// A scan in progress.
struct Scanning {
    root: PathBuf,
    progress: Arc<Progress>,
    /// Polls for the result; dropped with the scan, which stops it.
    task: Option<Task<()>>,
}

impl Drop for Scanning {
    fn drop(&mut self) {
        self.progress.cancel();
    }
}

/// One rectangle of the layout.
#[derive(Debug, Clone)]
struct Tile {
    rect: Rect,
    /// The tile of the directory it is in; none at the top level.
    parent: Option<u32>,
    /// Its position among the children of its directory's node.
    index: u32,
    depth: u16,
    is_dir: bool,
    /// The extension colour of a file (an index into the legend).
    color: Option<u8>,
    /// What to write in it: a directory's header, a file's name.
    label: Option<SharedString>,
}

/// The tiles for one size of the canvas and one state of the tree.
struct Layout {
    key: (u64, i32, i32, i32),
    tiles: Vec<Tile>,
}

/// Sizes the layout needs, in pixels.
#[derive(Clone, Copy)]
struct Metrics {
    /// A directory's header strip.
    header: f32,
    /// The rough width of a character, to tell whether a label fits.
    char_width: f32,
}

pub struct Treemap {
    /// The directory shown: the panel's.
    root: Option<PathBuf>,
    /// The panel shows something that is not a local directory.
    unsupported: bool,
    scanned: Option<Scanned>,
    scanning: Option<Scanning>,
    /// The last scan found no readable directory.
    failed: bool,
    /// Bumped whenever what is shown changes, so the layout is redone.
    generation: u64,
    layout: Rc<RefCell<Option<Layout>>>,
    /// Where the canvas was painted, for hit tests.
    origin: Rc<Cell<Point<Pixels>>>,
    hovered: Option<usize>,
    /// Where the mouse is over the map, to find the tile under it again
    /// when the layout changes.
    mouse: Option<Point<Pixels>>,
    /// Where the map was last laid out.
    bounds: Option<Bounds<Pixels>>,
    /// The name of the entry under the panel's cursor, outlined in the map
    /// (what F5, F6 or F8 would act on).
    cursor: Option<String>,
    /// The tiles, painted as a view of their own (see [`MapView`]).
    map: Option<Entity<MapView>>,
}

/// The tiles of the map. A view of its own so that it is cached: moving the
/// mouse repaints only the outlines, not thousands of tiles.
struct MapView {
    treemap: WeakEntity<Treemap>,
    layout: Rc<RefCell<Option<Layout>>>,
    origin: Rc<Cell<Point<Pixels>>>,
}

impl Render for MapView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::new(cx);
        let treemap = self.treemap.clone();
        let (layout, origin) = (self.layout.clone(), self.origin.clone());
        canvas(
            move |bounds, window, cx| {
                treemap
                    .update(cx, |this, _| this.ensure_layout(bounds, window))
                    .ok();
            },
            move |_, _, window, cx| {
                if let Some(layout) = layout.borrow().as_ref() {
                    paint_map(&layout.tiles, origin.get(), &palette, window, cx);
                }
            },
        )
        .size_full()
    }
}

impl EventEmitter<TreemapEvent> for Treemap {}

impl Treemap {
    pub fn new() -> Self {
        Treemap {
            root: None,
            unsupported: false,
            scanned: None,
            scanning: None,
            failed: false,
            generation: 0,
            layout: Rc::new(RefCell::new(None)),
            origin: Rc::new(Cell::new(Point::default())),
            hovered: None,
            mouse: None,
            bounds: None,
            cursor: None,
            map: None,
        }
    }

    /// The entry under the panel's cursor, by name.
    pub fn set_cursor(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        if self.cursor != name {
            self.cursor = name;
            cx.notify();
        }
    }

    /// The top-level tile of the cursor's entry.
    fn cursor_tile(&self) -> Option<usize> {
        let name = self.cursor.as_deref()?;
        let (_, node, _) = self.shown()?;
        let index = node.children.iter().position(|c| &*c.name == name)? as u32;
        let layout = self.layout.borrow();
        layout
            .as_ref()?
            .tiles
            .iter()
            .position(|t| t.parent.is_none() && t.index == index)
    }

    /// Show `path`: from the tree already read when it is inside it, else
    /// read it.
    pub fn show(&mut self, path: &Location, cx: &mut Context<Self>) {
        let Some(local) = path
            .as_local()
            .filter(|p| !platform::is_roots_path(p))
            .map(Path::to_path_buf)
        else {
            if !self.unsupported {
                self.unsupported = true;
                self.root = None;
                self.scanning = None;
                self.hovered = None;
                self.changed(cx);
                cx.notify();
            }
            return;
        };
        self.unsupported = false;
        if self.root.as_ref() == Some(&local) {
            return;
        }
        self.root = Some(local.clone());
        self.hovered = None;
        self.changed(cx);
        let covered = self.scanned.as_ref().is_some_and(|s| {
            s.complete
                && local
                    .strip_prefix(&s.root)
                    .is_ok_and(|rel| s.node.descend(rel).is_some())
        });
        // A scan of a directory above it will cover it too.
        let coming = self
            .scanning
            .as_ref()
            .is_some_and(|s| local.starts_with(&s.root));
        if !covered && !coming {
            self.start_scan(local, cx);
        }
        cx.notify();
    }

    /// The panel shows another view: stop a scan (it would keep the disk
    /// busy for nothing) and read again on the way back if it did not finish.
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if self.scanning.take().is_some() {
            self.root = None;
            if self.scanned.as_ref().is_some_and(|s| !s.complete) {
                self.scanned = None;
                self.changed(cx);
            }
            cx.notify();
        }
    }

    /// Read the shown directory again (`Ctrl+R`).
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.root.clone() {
            self.start_scan(root, cx);
            cx.notify();
        }
    }

    fn start_scan(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        log::debug!("treemap: scanning {}", root.display());
        let progress = Arc::new(Progress::default());
        let (tx, mut rx) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("treemap-scan".into())
            .spawn({
                let (root, progress) = (root.clone(), progress.clone());
                move || {
                    let started = std::time::Instant::now();
                    let node = scan::scan(&root, &progress);
                    log::debug!(
                        "treemap: {} scanned in {:?}: {} files",
                        root.display(),
                        started.elapsed(),
                        progress.files.load(Ordering::Relaxed)
                    );
                    let extensions = progress.top_extensions(COLORED_EXTENSIONS);
                    tx.send((node, extensions)).ok();
                }
            })
            .ok();
        let task = cx.spawn({
            let (root, progress) = (root.clone(), progress.clone());
            async move |this, cx| {
                let mut drawn = 0;
                loop {
                    cx.background_executor().timer(PROGRESS_TICK).await;
                    let done = match rx.try_recv() {
                        Ok(Some(result)) => Some(result),
                        Ok(None) => None,
                        // The thread is gone without a word (it panicked).
                        Err(_) => Some((None, Vec::new())),
                    };
                    if let Some((node, extensions)) = done {
                        this.update(cx, |this, cx| {
                            this.finish_scan(root.clone(), node, extensions, cx);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                    // What it found so far, copied off the main thread;
                    // nothing new to draw while it waits on the disk.
                    let files = progress.files.load(Ordering::Relaxed);
                    let snapshot = if files != drawn {
                        drawn = files;
                        let progress = progress.clone();
                        cx.background_spawn(async move {
                            let node = progress.snapshot()?;
                            Some((node, progress.top_extensions(COLORED_EXTENSIONS)))
                        })
                        .await
                    } else {
                        None
                    };
                    let alive = this.update(cx, |this, cx| {
                        if let Some((node, extensions)) = snapshot {
                            this.show_snapshot(&root, node, extensions, cx);
                        }
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }
        });
        self.scanning = Some(Scanning {
            root,
            progress,
            task: Some(task),
        });
    }

    /// What is shown changed: lay it out and paint the tiles again. The map
    /// is told after the current update: this also runs while the panel
    /// renders (it shows the treemap's directory), and a view notified
    /// during a frame is not drawn again until something else asks for one.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        if let Some(map) = self.map.clone() {
            cx.defer(move |cx| map.update(cx, |_, cx| cx.notify()));
        }
    }

    /// Draw what the running scan of `root` found so far.
    fn show_snapshot(
        &mut self,
        root: &Path,
        node: Node,
        extensions: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.scanning.as_ref().map(|s| s.root.as_path()) != Some(root) {
            return;
        }
        self.failed = false;
        let extensions = self.keep_colours(extensions);
        self.scanned = Some(Scanned {
            root: root.to_path_buf(),
            node,
            extensions,
            complete: false,
        });
        self.changed(cx);
    }

    /// The extensions of a new snapshot (largest first), each that was
    /// coloured before keeping its colour, so the map does not change
    /// colours a few times a second as the scan goes.
    fn keep_colours(&self, extensions: Vec<String>) -> Vec<String> {
        let before = self.scanned.as_ref().map_or(&[][..], |s| &s.extensions[..]);
        keep_colours(before, extensions)
    }

    fn finish_scan(
        &mut self,
        root: PathBuf,
        node: Option<Node>,
        extensions: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.scanning.as_ref().map(|s| &s.root) != Some(&root) {
            return;
        }
        // Called from the task itself: let it finish rather than drop it.
        if let Some(mut scanning) = self.scanning.take()
            && let Some(task) = scanning.task.take()
        {
            task.detach();
        }
        self.failed = node.is_none();
        let extensions = self.keep_colours(extensions);
        self.scanned = node.map(|node| Scanned {
            root,
            node,
            extensions,
            complete: true,
        });
        self.hovered = None;
        self.changed(cx);
    }

    /// The panel's listing of `path` was read again: bring the tree in line
    /// with it. Hidden entries the listing leaves out stay as they are.
    pub fn listing_changed(
        &mut self,
        path: &Location,
        entries: &[Entry],
        show_hidden: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(local) = path.as_local() else {
            return;
        };
        let Some(scanned) = self.scanned.as_mut() else {
            return;
        };
        let Ok(rel) = local.strip_prefix(&scanned.root) else {
            return;
        };
        let mut listing: Vec<(String, bool, u64)> = entries
            .iter()
            .filter(|e| !e.is_parent && e.depth == 0)
            .map(|e| (e.name.clone(), e.is_dir(), e.size))
            .collect();
        if !show_hidden && let Some(node) = scanned.node.descend(rel) {
            listing.extend(
                node.children
                    .iter()
                    .filter(|c| c.name.starts_with('.'))
                    .map(|c| (c.name.to_string(), c.is_dir, c.size)),
            );
        }
        // Directories are not in a listing's sizes: keep what the scan found.
        if scanned.node.sync(rel, &listing) == Some(true) {
            self.hovered = None;
            self.changed(cx);
            cx.notify();
        }
    }

    /// The node of the shown directory.
    fn shown(&self) -> Option<(&Scanned, &Node, &Path)> {
        let root = self.root.as_deref()?;
        let scanned = self.scanned.as_ref()?;
        let rel = root.strip_prefix(&scanned.root).ok()?;
        Some((scanned, scanned.node.descend(rel)?, root))
    }

    /// The node and path of a tile.
    fn tile_target(&self, ix: usize) -> Option<(&Node, PathBuf)> {
        let layout = self.layout.borrow();
        let tiles = &layout.as_ref()?.tiles;
        let mut chain = Vec::new();
        let mut at = Some(ix as u32);
        while let Some(i) = at {
            let tile = tiles.get(i as usize)?;
            chain.push(tile.index as usize);
            at = tile.parent;
        }
        drop(layout);
        let (_, mut node, root) = self.shown()?;
        let mut path = root.to_path_buf();
        for index in chain.into_iter().rev() {
            node = node.children.get(index)?;
            path.push(&*node.name);
        }
        Some((node, path))
    }

    /// The deepest tile under `position` (window coordinates).
    fn tile_at(&self, position: Point<Pixels>) -> Option<usize> {
        let origin = self.origin.get();
        let (x, y) = (
            f32::from(position.x - origin.x),
            f32::from(position.y - origin.y),
        );
        let layout = self.layout.borrow();
        let tiles = &layout.as_ref()?.tiles;
        // Children come after their directory: the last hit is the deepest.
        tiles.iter().rposition(|t| t.rect.contains(x, y))
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.mouse = Some(event.position);
        let hovered = self.tile_at(event.position);
        if hovered != self.hovered {
            self.hovered = hovered;
            cx.notify();
        }
    }

    fn on_click(&mut self, event: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tile_at(event.position()) else {
            return;
        };
        let Some((node, path)) = self.tile_target(ix) else {
            return;
        };
        let Some(root) = self.root.clone() else {
            return;
        };
        if event.click_count() >= 2 {
            // Into a directory; a file shows the directory it is in.
            let (dir, select) = if node.is_dir {
                (path, None)
            } else {
                let parent = path.parent().map(Path::to_path_buf).unwrap_or(root);
                (parent, Some(Location::Local(path)))
            };
            cx.emit(TreemapEvent::Open {
                dir: Location::Local(dir),
                select,
            });
            return;
        }
        // The entry of the shown directory the tile is in.
        if let Ok(rel) = path.strip_prefix(&root)
            && let Some(first) = rel.components().next()
        {
            cx.emit(TreemapEvent::Select(Location::Local(root.join(first))));
        }
    }

    /// The line under the map: progress, what is under the mouse, or the
    /// whole directory.
    fn status(&self) -> String {
        if self.unsupported {
            return t!("The treemap shows local directories only").to_string();
        }
        let progress = self.scanning.as_ref().map(|scanning| {
            let files = scanning.progress.files.load(Ordering::Relaxed);
            let bytes = scanning.progress.bytes.load(Ordering::Relaxed);
            format!(
                "{} {} · {}",
                t!("Scanning…"),
                tn!("{n} file", "{n} files", files),
                human_size(bytes)
            )
        });
        let hovered = self.hovered_status();
        if let Some(progress) = progress {
            return match hovered {
                Some(hovered) => format!("{progress}  │  {hovered}"),
                None => progress,
            };
        }
        if self.failed {
            return t!("The directory cannot be read").to_string();
        }
        if let Some(hovered) = hovered {
            return hovered;
        }
        match self.shown() {
            Some((_, node, root)) => describe(node, &platform::display_name(root)),
            None => String::new(),
        }
    }

    /// What is under the mouse: path, size, files.
    fn hovered_status(&self) -> Option<String> {
        let (node, path) = self.tile_target(self.hovered?)?;
        let rel = path.strip_prefix(self.root.as_ref()?).unwrap_or(&path);
        Some(describe(node, &rel.to_string_lossy()))
    }

    /// Lay out the shown directory in `bounds`, unless it already is.
    fn ensure_layout(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        self.bounds = Some(bounds);
        self.origin.set(bounds.origin);
        let rem = window.rem_size();
        let key = (
            self.generation,
            f32::from(bounds.size.width) as i32,
            f32::from(bounds.size.height) as i32,
            (f32::from(rem) * 100.0) as i32,
        );
        if self.layout.borrow().as_ref().is_some_and(|l| l.key == key) {
            return;
        }
        let metrics = Metrics {
            header: f32::from(rem) * LABEL_REMS * 1.5,
            char_width: f32::from(rem) * LABEL_REMS * 0.6,
        };
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            w: f32::from(bounds.size.width),
            h: f32::from(bounds.size.height),
        };
        let tiles = match self.shown() {
            Some((scanned, node, _)) => {
                let mut tiles = Vec::new();
                lay_out(
                    node,
                    rect,
                    0,
                    None,
                    metrics,
                    &scanned.extensions,
                    &mut tiles,
                );
                tiles
            }
            None => Vec::new(),
        };
        *self.layout.borrow_mut() = Some(Layout { key, tiles });
        // The tiles moved: whatever is under the mouse now.
        self.hovered = self.mouse.and_then(|p| self.tile_at(p));
    }
}

impl Default for Treemap {
    fn default() -> Self {
        Self::new()
    }
}

/// `next` (largest first) reordered so that an extension also in `before`
/// stays at its place there, which is its colour; the others fill the free
/// places in their order.
fn keep_colours(before: &[String], next: Vec<String>) -> Vec<String> {
    let mut places: Vec<Option<String>> = (0..next.len())
        .map(|i| before.get(i).filter(|ext| next.contains(ext)).cloned())
        .collect();
    let kept: Vec<String> = places.iter().flatten().cloned().collect();
    let mut rest = next.into_iter().filter(|ext| !kept.contains(ext));
    for place in &mut places {
        if place.is_none() {
            *place = rest.next();
        }
    }
    places.into_iter().flatten().collect()
}

/// A line of the status: a name, its size and files.
fn describe(node: &Node, name: &str) -> String {
    if node.is_dir {
        let files = tn!("{n} file", "{n} files", node.files);
        format!("{name} · {} · {files}", human_size(node.size))
    } else {
        format!("{name} · {}", human_size(node.size))
    }
}

/// The size of the labels.
const LABEL_REMS: f32 = 0.75;

/// Tiles for the children of `node` in `rect`, and for theirs in turn.
fn lay_out(
    node: &Node,
    rect: Rect,
    depth: u16,
    parent: Option<u32>,
    m: Metrics,
    extensions: &[String],
    out: &mut Vec<Tile>,
) {
    let count = node.children.iter().take_while(|c| c.size > 0).count();
    if count == 0 || rect.w < 1.0 || rect.h < 1.0 {
        return;
    }
    let mut sizes: Vec<f64> = node.children[..count]
        .iter()
        .map(|c| c.size as f64)
        .collect();
    // A snapshot of a running scan leaves out what is too small to draw:
    // its space stays empty rather than going to the rest.
    let listed: u64 = node.children[..count].iter().map(|c| c.size).sum();
    if node.size > listed {
        sizes.push((node.size - listed) as f64);
    }
    let rects = squarify(&sizes, rect);
    for (index, (child, r)) in node.children[..count].iter().zip(rects).enumerate() {
        // Too small to see (or to point at): the rest is smaller still.
        if r.w < 3.0 || r.h < 3.0 {
            if r.w * r.h < 1.0 {
                break;
            }
            continue;
        }
        if out.len() >= MAX_TILES {
            return;
        }
        let ix = out.len() as u32;
        let fits_header = r.h >= m.header * 2.0 && r.w >= m.char_width * 4.0;
        let label = if child.is_dir {
            fits_header.then(|| format!("{}  {}", child.name, human_size(child.size)).into())
        } else {
            (r.h >= m.header && r.w >= m.char_width * 4.0).then(|| child.name.to_string().into())
        };
        let color = (!child.is_dir)
            .then(|| scan::extension(&child.name))
            .flatten()
            .and_then(|ext| extensions.iter().position(|e| *e == ext))
            .map(|i| i as u8);
        out.push(Tile {
            rect: r,
            parent,
            index: index as u32,
            depth,
            is_dir: child.is_dir,
            color,
            label,
        });
        if child.is_dir && r.w >= 6.0 && r.h >= 6.0 {
            let top = if fits_header { m.header } else { 2.0 };
            lay_out(
                child,
                r.inset(2.0, top, 2.0, 2.0),
                depth + 1,
                Some(ix),
                m,
                extensions,
                out,
            );
        }
    }
}

/// The colours the map is painted with.
#[derive(Clone)]
struct Palette {
    background: Hsla,
    /// Directory boxes, alternating with depth.
    dirs: [Hsla; 2],
    dir_border: Hsla,
    /// Files by extension, in the legend's order.
    files: Vec<Hsla>,
    /// Files of the other extensions.
    other: Hsla,
    text: Hsla,
    hover: Hsla,
    cursor: Hsla,
}

impl Palette {
    fn new(cx: &App) -> Self {
        let t = cx.theme();
        Palette {
            background: t.background,
            dirs: [t.secondary, t.muted],
            dir_border: t.border,
            files: [
                t.blue, t.green, t.yellow, t.magenta, t.cyan, t.red, t.chart_1, t.chart_2,
                t.chart_3, t.chart_4,
            ]
            .into_iter()
            .map(|c| c.opacity(0.7))
            .collect(),
            other: t.muted_foreground.opacity(0.45),
            text: t.foreground,
            hover: t.primary,
            cursor: t.list_active_border,
        }
    }

    fn file(&self, color: Option<u8>) -> Hsla {
        color
            .and_then(|c| self.files.get(c as usize).copied())
            .unwrap_or(self.other)
    }
}

fn to_bounds(origin: Point<Pixels>, r: Rect) -> Bounds<Pixels> {
    Bounds {
        origin: point(origin.x + px(r.x), origin.y + px(r.y)),
        size: size(px(r.w), px(r.h)),
    }
}

/// Paint the tiles and their labels.
fn paint_map(
    tiles: &[Tile],
    origin: Point<Pixels>,
    palette: &Palette,
    window: &mut Window,
    cx: &mut App,
) {
    for tile in tiles {
        let bounds = to_bounds(origin, tile.rect);
        let border = if tile.rect.w > 3.0 && tile.rect.h > 3.0 {
            px(1.)
        } else {
            px(0.)
        };
        let (fill_color, border_color) = if tile.is_dir {
            (palette.dirs[tile.depth as usize % 2], palette.dir_border)
        } else {
            (palette.file(tile.color), palette.background)
        };
        window.paint_quad(quad(
            bounds,
            px(0.),
            fill_color,
            border,
            border_color,
            BorderStyle::Solid,
        ));
    }
    let font = window.text_style().font();
    let font_size = window.rem_size() * LABEL_REMS;
    let line_height = font_size * 1.3;
    for tile in tiles {
        let Some(label) = &tile.label else {
            continue;
        };
        let bounds = to_bounds(origin, tile.rect.inset(4.0, 1.0, 3.0, 0.0));
        let Some(line) = fit_label(label, bounds.size.width, &font, font_size, palette, window)
        else {
            continue;
        };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            line.paint(
                bounds.origin,
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
        });
    }
}

/// Outline the tile of the panel's cursor and the one under the mouse.
fn paint_marks(
    tiles: &[Tile],
    origin: Point<Pixels>,
    marks: [(Option<usize>, Hsla); 2],
    window: &mut Window,
) {
    for (tile, color) in marks {
        if let Some(tile) = tile.and_then(|t| tiles.get(t)) {
            window.paint_quad(quad(
                to_bounds(origin, tile.rect),
                px(0.),
                transparent_black(),
                px(2.),
                color,
                BorderStyle::Solid,
            ));
        }
    }
}

/// `label` shaped to fit `width`, cut with an ellipsis if need be; nothing
/// when not even a few characters fit.
fn fit_label(
    label: &SharedString,
    width: Pixels,
    font: &Font,
    font_size: Pixels,
    palette: &Palette,
    window: &mut Window,
) -> Option<ShapedLine> {
    let shape = |text: SharedString, window: &mut Window| {
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color: palette.text,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(text, font_size, &[run], None)
    };
    let line = shape(label.clone(), window);
    if line.width <= width {
        return Some(line);
    }
    let chars = label.chars().count();
    let keep = (chars as f32 * f32::from(width) / f32::from(line.width)) as usize;
    if keep < 4 {
        return None;
    }
    let cut: String = label.chars().take(keep - 1).collect();
    Some(shape(format!("{cut}…").into(), window))
}

impl Render for Treemap {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The outlines below are tiles of the new layout, not the last one.
        if let Some(bounds) = self.bounds {
            self.ensure_layout(bounds, window);
        }
        let palette = Palette::new(cx);
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let status = self.status();
        let legend: Vec<(String, Hsla)> = self
            .scanned
            .as_ref()
            .filter(|_| self.shown().is_some())
            .map(|s| {
                s.extensions
                    .iter()
                    .enumerate()
                    .map(|(i, ext)| (format!(".{ext}"), palette.file(Some(i as u8))))
                    .collect()
            })
            .unwrap_or_default();
        // The tiles in a view of their own, painted again only when the
        // layout changes; the outlines go over them.
        let map = match &self.map {
            Some(map) => map.clone(),
            None => {
                let treemap = cx.entity().downgrade();
                let (layout, origin) = (self.layout.clone(), self.origin.clone());
                let map = cx.new(|_| MapView {
                    treemap,
                    layout,
                    origin,
                });
                self.map = Some(map.clone());
                map
            }
        };
        let layout = self.layout.clone();
        let origin = self.origin.clone();
        let marks = [
            (self.cursor_tile(), palette.cursor),
            (self.hovered, palette.hover),
        ];
        let overlay = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                if let Some(layout) = layout.borrow().as_ref() {
                    paint_marks(&layout.tiles, origin.get(), marks, window);
                }
            },
        )
        .absolute()
        .inset_0();
        v_flex()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .id("treemap")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if !hovered {
                            this.mouse = None;
                            if this.hovered.take().is_some() {
                                cx.notify();
                            }
                        }
                    }))
                    .on_click(cx.listener(Self::on_click))
                    .relative()
                    .child(AnyView::from(map).cached(StyleRefinement::default().size_full()))
                    .child(overlay),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h(rems(1.375))
                    .px_2()
                    .gap_3()
                    .border_t_1()
                    .border_color(border)
                    .text_xs()
                    .text_color(muted)
                    .overflow_hidden()
                    // The status first; the legend takes what is left.
                    .child(div().flex_none().max_w_full().truncate().child(status))
                    .when(!legend.is_empty(), |bar| {
                        bar.child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_2()
                                .children(legend.into_iter().map(|(ext, color)| {
                                    h_flex()
                                        .flex_none()
                                        .gap_1()
                                        .child(div().size(rems(0.625)).rounded_sm().bg(color))
                                        .child(ext)
                                })),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::keep_colours;

    #[test]
    fn colours_stay_with_their_extensions() {
        let v = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // mkv overtook jpg, pdf dropped out for zip.
        let before = v(&["jpg", "mkv", "pdf"]);
        let next = v(&["mkv", "jpg", "zip"]);
        assert_eq!(keep_colours(&before, next), v(&["jpg", "mkv", "zip"]));
        // More coloured than before: the new ones take the places after.
        assert_eq!(
            keep_colours(&v(&["a"]), v(&["b", "a", "c"])),
            v(&["a", "b", "c"])
        );
        assert_eq!(keep_colours(&[], v(&["x", "y"])), v(&["x", "y"]));
    }
}
