//! One file panel: a directory listing with cursor, marks and a path bar.

pub mod preview;
pub mod state;
pub mod treemap;
pub mod view;

use std::cell::Cell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::vfs::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::clipboard::FileClipboard;
use crate::config::PanelConfig;
use crate::fs::format::{format_mode, format_time, human_size, owner_name};
use crate::fs::search::search_tree;
use crate::fs::{
    Entry, EntryKind, ReadOptions, Sort, SortDir, SortKey, extension, parent_entry, read_roots,
    read_tree,
};
use crate::keymap::*;
use crate::platform;
use crate::settings::FileIcons;
use crate::terminal::{Launch, TerminalEvent, TerminalView};
use crate::ui::{h_flex, v_flex};
use preview::PreviewPane;
use state::{Filter, PanelState};
use view::{Column, ColumnWidths, Columns, PreviewMode, ViewMode};

/// Row height in rems, so the list follows the UI scale.
pub const ROW_HEIGHT_REMS: f32 = 1.5;
/// Width of a name cell in the brief view.
const BRIEF_CELL_REMS: f32 = 14.0;
/// Size of a thumbnail cell (square image above a one-line label).
const THUMB_CELL_REMS: f32 = 8.0;
const THUMB_IMAGE_REMS: f32 = 6.0;
const THUMB_ROW_REMS: f32 = 7.75;

/// Payload of the rubber band selection drag: which panel owns it. Drag-move
/// events reach every panel, so the others must ignore it.
#[derive(Clone, Copy, Debug)]
pub struct MarqueeDrag {
    panel: usize,
}

/// Payload of a column edge drag in the header: which panel owns it.
#[derive(Clone, Copy, Debug)]
pub struct ColumnResizeDrag {
    panel: usize,
}

/// A column edge being dragged: the column (`None` is the name), where the
/// press was and the column's width then.
#[derive(Clone, Copy, Debug)]
struct ColumnResize {
    column: Option<Column>,
    start_x: Pixels,
    start_width: Pixels,
}

/// Invisible drag preview for the rubber band and the column edges.
struct EmptyPreview;

impl Render for EmptyPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// An in-progress rubber band selection, in window coordinates.
struct Marquee {
    start: Point<Pixels>,
    current: Point<Pixels>,
    /// Marks to keep (Ctrl/Shift drag adds to them).
    base: std::collections::BTreeSet<usize>,
}

/// What the top of a scrolled panel shows, kept across a refresh.
struct ViewAnchor {
    location: Location,
    /// How far the view starts into the entry's row.
    into: Pixels,
    row_height: Pixels,
}

/// Entries being dragged with the mouse: the cursor entry, or the marked
/// entries of the panel dragged from. Those are read when dropped, not for
/// each marked row drawn (thousands of marks made every frame slow).
#[derive(Clone)]
pub struct DragEntries {
    source: WeakEntity<FilePanel>,
    /// The entry dragged when it is not marked.
    single: Option<Location>,
    label: String,
}

/// The little label that follows the mouse while dragging.
pub struct DragPreview {
    label: String,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .child(self.label.clone())
    }
}

pub enum PanelEvent {
    /// The panel (or its path editor) received focus.
    Focused,
    /// Something worth persisting changed (path, hidden toggle).
    Changed,
    /// Escape with nothing left to clear: cancel a running operation, if any.
    CancelRequested,
    /// Entries were dropped onto `dest` (a directory shown in this panel).
    Dropped {
        paths: Vec<Location>,
        dest: Location,
    },
    /// The star next to the path: bookmark this directory, or drop the bookmark.
    ToggleFavorite(Location),
    /// Pick mode: Enter or a double click on a file (an archive counts as a
    /// file); the picker decides what that means.
    Activated(Location),
}

/// What the portal picker is choosing with this panel. Files are reported
/// as [`PanelEvent::Activated`] instead of being opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickMode {
    Files,
    Directory,
    Save,
}

pub struct FilePanel {
    pub index: usize,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    pub state: PanelState,
    path_input: Entity<InputState>,
    editing_path: bool,
    filter_input: Entity<InputState>,
    /// Cancel flag of the running recursive search, if any.
    search_cancel: Option<Arc<AtomicBool>>,
    search_debounce: Option<Task<()>>,
    searching: bool,
    generation: u64,
    load_task: Option<Task<()>>,
    /// Free space on the disk of a local directory, as last measured.
    free_space: Option<(PathBuf, u64)>,
    /// The measurement under way and its directory.
    free_task: Option<(PathBuf, Task<()>)>,
    /// The network share Windows' credential dialog was shown for since the
    /// user last navigated: a reload that is refused again shows the error
    /// instead of asking once more.
    login_asked: Option<String>,
    /// The window's native handle, the owner of that dialog.
    #[cfg(windows)]
    hwnd: Option<isize>,
    /// Directory watch: the local directories this panel currently shows.
    watch: crate::watch::Handle,
    watched: Vec<PathBuf>,
    /// Last left mouse press in the body: where a rubber band would start, and
    /// whether it landed on a marked row (then the row's file drag must win).
    pending_press: Option<(Point<Pixels>, Modifiers, bool)>,
    /// Set by the row handler: the press landed on the row that already had the cursor.
    press_on_cursor: bool,
    marquee: Option<Marquee>,
    /// The destination palette points at this panel.
    highlighted: bool,
    /// Keep the active look while the focus is lent to the Agents panel.
    focus_lent: bool,
    /// Set by the portal picker: files are reported, not opened.
    pick: Option<PickMode>,
    view: ViewMode,
    columns: Columns,
    column_resize: Option<ColumnResize>,
    /// The width of the name column's header at the last paint: where a
    /// drag starts from while the name fills the rest of the row.
    name_head_width: Rc<Cell<Pixels>>,
    /// The preview of the cursor entry: where, and its share of the panel.
    preview: PreviewMode,
    preview_size: f32,
    /// The divider between the list and the preview.
    preview_split: Entity<ResizableState>,
    /// `preview_size` still has to be applied to a fresh split.
    preview_size_pending: bool,
    /// Created when the preview is first shown.
    preview_pane: Option<Entity<PreviewPane>>,
    /// Entries per line in a grid view (1 in the full view); measured from
    /// the body width at the last render.
    per_row: usize,
    /// Scroll to the cursor at the next render (after a view change).
    pending_scroll: bool,
    /// The shell of the terminal view: started when the view is first
    /// shown, kept while the panel lives (the listing views leave it running).
    terminal: Option<(Entity<TerminalView>, Subscription)>,
    /// The treemap view: made when first shown, keeping its scanned tree
    /// while the panel lives.
    treemap: Option<(Entity<treemap::Treemap>, Subscription)>,
    /// The listing view to go back to when the shell exits.
    file_view: ViewMode,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for FilePanel {}

impl Drop for FilePanel {
    fn drop(&mut self) {
        for dir in &self.watched {
            self.watch.unwatch(dir);
        }
    }
}

impl Focusable for FilePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Theme colours copied out so render closures do not borrow `cx`.
#[derive(Clone)]
struct Colors {
    primary: Hsla,
    list_active_border: Hsla,
    list_even: Hsla,
    muted_foreground: Hsla,
    foreground: Hsla,
    list_hover: Hsla,
    list_head: Hsla,
    border: Hsla,
    yellow: Hsla,
    blue: Hsla,
}

impl FilePanel {
    pub fn new(
        index: usize,
        cfg: PanelConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let path_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Path")));
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("Filter… (* and ? for globs)")));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.on_focus_in(&focus_handle, window, |_this, _window, cx| {
            cx.emit(PanelEvent::Focused);
            cx.notify();
        }));
        // Focus given to the panel (Tab, a click on its title, the grid)
        // goes on to the shell in the terminal view.
        subscriptions.push(cx.on_focus(&focus_handle, window, |this, window, cx| {
            if this.view == ViewMode::Terminal
                && let Some((terminal, _)) = &this.terminal
            {
                let handle = terminal.read(cx).focus_handle().clone();
                window.defer(cx, move |window, cx| handle.focus(window, cx));
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |this, _input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.on_filter_changed(cx),
                InputEvent::PressEnter { .. } => this.focus_handle.focus(window, cx),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &path_input,
            window,
            |this, _input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.confirm_path(window, cx),
                InputEvent::Blur => {
                    if this.editing_path {
                        this.editing_path = false;
                        cx.notify();
                    }
                }
                _ => {}
            },
        ));

        let sort = Sort {
            key: cfg.sort,
            dir: if cfg.sort_desc {
                SortDir::Desc
            } else {
                SortDir::Asc
            },
        };
        let mut this = Self {
            index,
            focus_handle,
            scroll: UniformListScrollHandle::new(),
            state: PanelState::new(cfg.path.clone(), cfg.show_hidden, sort),
            path_input,
            editing_path: false,
            filter_input,
            search_cancel: None,
            search_debounce: None,
            searching: false,
            generation: 0,
            load_task: None,
            free_space: None,
            free_task: None,
            login_asked: None,
            #[cfg(windows)]
            hwnd: None,
            watch: crate::watch::handle(cx),
            watched: Vec::new(),
            pending_press: None,
            press_on_cursor: false,
            marquee: None,
            highlighted: false,
            focus_lent: false,
            pick: None,
            view: cfg.view,
            columns: cfg.columns,
            column_resize: None,
            name_head_width: Rc::new(Cell::new(px(0.))),
            preview: cfg.preview,
            preview_size: clamp_preview_size(cfg.preview_size),
            preview_split: cx.new(|_| ResizableState::default()),
            preview_size_pending: true,
            preview_pane: None,
            per_row: 1,
            pending_scroll: false,
            terminal: None,
            treemap: None,
            file_view: match cfg.view {
                ViewMode::Terminal => ViewMode::Full,
                view => view,
            },
            _subscriptions: subscriptions,
        };
        this.load(cfg.path, None, cx);
        this
    }

    /// Draw the accent border even without focus (the destination palette
    /// points at this panel).
    /// The focus sits in the Agents panel: this panel stays the active one
    /// visually, so the user (and the agent) see which panel is meant.
    pub fn set_focus_lent(&mut self, lent: bool, cx: &mut Context<Self>) {
        if self.focus_lent != lent {
            self.focus_lent = lent;
            cx.notify();
        }
    }

    pub fn set_highlighted(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.highlighted != on {
            self.highlighted = on;
            cx.notify();
        }
    }

    pub fn path(&self) -> &Location {
        &self.state.path
    }

    /// Absolute paths an operation acts on (marked entries, else the cursor entry).
    pub fn selected_paths(&self) -> Vec<Location> {
        self.state
            .selected_entries()
            .into_iter()
            .map(|e| e.location.clone())
            .collect()
    }

    /// What a drop of `drag` onto this panel moves or copies.
    fn dragged_paths(&self, drag: &DragEntries, cx: &Context<Self>) -> Vec<Location> {
        if let Some(single) = &drag.single {
            return vec![single.clone()];
        }
        // Dropped onto the panel it came from: that one is being updated.
        if drag.source.entity_id() == cx.entity_id() {
            return self.selected_paths();
        }
        drag.source
            .upgrade()
            .map(|panel| panel.read(cx).selected_paths())
            .unwrap_or_default()
    }

    /// Path of the entry under the cursor, unless it is `..`.
    pub fn current_path(&self) -> Option<Location> {
        self.state
            .current()
            .filter(|e| !e.is_parent)
            .map(|e| e.location.clone())
    }

    /// Re-read the directory (and its expanded subdirectories), placing the
    /// cursor on `select` or keeping it on the current entry.
    pub fn refresh(&mut self, select: Option<Location>, cx: &mut Context<Self>) {
        if self.search_active() {
            self.start_search(cx);
            return;
        }
        let path = self.state.path.clone();
        self.load(path, select, cx);
    }

    pub fn config(&self) -> PanelConfig {
        PanelConfig {
            path: self.state.path.clone(),
            show_hidden: self.state.show_hidden,
            sort: self.state.sort.key,
            sort_desc: self.state.sort.dir == SortDir::Desc,
            view: self.view,
            columns: self.columns,
            preview: self.preview,
            preview_size: (self.preview_size * 100.0).round() / 100.0,
        }
    }

    /// Switch the view. The tree (expanded directories) only exists in the
    /// full view, so leaving it collapses everything.
    pub fn set_view(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.view == mode {
            return;
        }
        let leaving_full = self.view == ViewMode::Full;
        if self.view == ViewMode::Treemap
            && let Some((treemap, _)) = &self.treemap
        {
            treemap.update(cx, |treemap, cx| treemap.hide(cx));
        }
        self.view = mode;
        if mode != ViewMode::Terminal {
            self.file_view = mode;
        }
        self.sync_treemap(cx);
        // Only the full view scrolls sideways.
        let handle = self.scroll.0.borrow().base_handle.clone();
        let offset = handle.offset();
        if offset.x != px(0.) {
            handle.set_offset(point(px(0.), offset.y));
        }
        if leaving_full && !self.state.expanded.is_empty() {
            self.state.expanded.clear();
            self.reload(cx);
        }
        self.pending_scroll = true;
        cx.emit(PanelEvent::Changed);
        cx.notify();
    }

    fn on_set_view(&mut self, action: &SetView, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view(action.mode, cx);
        // Into the shell (a running one, or the next render starts it and
        // takes the focus there), or back from it to the listing.
        let handle = match &self.terminal {
            Some((terminal, _)) if self.view == ViewMode::Terminal => {
                terminal.read(cx).focus_handle().clone()
            }
            _ => self.focus_handle.clone(),
        };
        handle.focus(window, cx);
    }

    /// Start the shell of the terminal view when it is shown and there is
    /// none: the user's shell in the panel's directory (home for a remote
    /// one or an archive).
    fn ensure_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != ViewMode::Terminal || self.terminal.is_some() {
            return;
        }
        let cwd = self
            .state
            .path
            .as_local()
            .filter(|path| !platform::is_roots_path(path))
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::config::home_dir);
        let launch = Launch {
            program: crate::agents::detect::default_shell()
                .to_string_lossy()
                .into_owned(),
            // A login shell on macOS, as Terminal.app starts it.
            args: if cfg!(target_os = "macos") {
                vec!["-l".into()]
            } else {
                Vec::new()
            },
            cwd: Some(cwd),
            env: Vec::new(),
        };
        let terminal = cx.new(|cx| TerminalView::new(launch, cx));
        let subscription = cx.subscribe_in(
            &terminal,
            window,
            |this, terminal, event, window, cx| match event {
                TerminalEvent::TitleChanged => cx.notify(),
                // `exit` in the shell goes back to the listing; a failure
                // stays on screen with its Restart button.
                TerminalEvent::Exited => {
                    if terminal.read(cx).exited_cleanly() {
                        let focused = terminal.read(cx).focus_handle().is_focused(window);
                        this.terminal = None;
                        this.set_view(this.file_view, cx);
                        if focused {
                            this.focus_handle.focus(window, cx);
                        }
                    }
                }
            },
        );
        if self.focus_handle.is_focused(window) {
            let handle = terminal.read(cx).focus_handle().clone();
            window.defer(cx, move |window, cx| handle.focus(window, cx));
        }
        self.terminal = Some((terminal, subscription));
    }

    fn on_set_preview(&mut self, action: &SetPreview, _: &mut Window, cx: &mut Context<Self>) {
        self.set_preview(action.mode, cx);
    }

    fn on_cycle_preview(&mut self, _: &CyclePreview, _: &mut Window, cx: &mut Context<Self>) {
        self.set_preview(self.preview.next(), cx);
    }

    /// Show the preview at `mode`'s side (or hide it). The split starts from
    /// a fresh state: the kit keeps the sizes it measured once, and they would
    /// be stale for the other axis.
    pub fn set_preview(&mut self, mode: PreviewMode, cx: &mut Context<Self>) {
        if self.preview == mode {
            return;
        }
        self.preview = mode;
        self.preview_split = cx.new(|_| ResizableState::default());
        self.preview_size_pending = true;
        cx.emit(PanelEvent::Changed);
        cx.notify();
    }

    /// The list (with its column header) alone, or split with the preview.
    fn with_preview(
        &mut self,
        column_header: Option<impl IntoElement>,
        body: impl IntoElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let list = v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .size_full()
            .children(column_header)
            .child(body);
        if self.preview == PreviewMode::Off {
            return list.into_any_element();
        }
        let pane = match &self.preview_pane {
            Some(pane) => pane.clone(),
            None => {
                let panel = cx.entity().downgrade();
                let pane = cx.new(|_| PreviewPane::new(panel));
                self.preview_pane = Some(pane.clone());
                pane
            }
        };
        let current = self.state.current().cloned();
        let show_hidden = self.state.show_hidden;
        pane.update(cx, |pane, cx| {
            pane.set_target(current.as_ref(), show_hidden, window, cx)
        });

        // The saved share, once the split has been laid out.
        if self.preview_size_pending {
            let state = self.preview_split.read(cx);
            if state.container_size() > px(0.) && state.sizes().len() == 2 {
                self.preview_size_pending = false;
                let fractions = [1.0 - self.preview_size, self.preview_size];
                crate::layout::grid::apply_fractions_to(
                    &self.preview_split,
                    &fractions,
                    window,
                    cx,
                );
            }
        }

        let group = match self.preview {
            PreviewMode::Right => h_resizable(("preview-split", self.index)),
            _ => v_resizable(("preview-split", self.index)),
        };
        group
            .with_state(&self.preview_split)
            .on_resize(cx.listener(|this, state: &Entity<ResizableState>, _, cx| {
                if let Some(fractions) = crate::layout::grid::fractions_of(state.read(cx), 2) {
                    this.preview_size = clamp_preview_size(fractions[1]);
                    cx.emit(PanelEvent::Changed);
                }
            }))
            .child(
                resizable_panel()
                    .size_range(px(60.)..Pixels::MAX)
                    .child(list),
            )
            .child(
                resizable_panel().size_range(px(60.)..Pixels::MAX).child(
                    div()
                        .size_full()
                        .border_color(cx.theme().border)
                        .map(|d| match self.preview {
                            PreviewMode::Right => d.border_l_1(),
                            _ => d.border_t_1(),
                        })
                        .child(pane),
                ),
            )
            .into_any_element()
    }

    fn on_toggle_column(&mut self, action: &ToggleColumn, _: &mut Window, cx: &mut Context<Self>) {
        self.columns.toggle(action.column);
        cx.emit(PanelEvent::Changed);
        cx.notify();
    }

    fn on_reset_column_widths(
        &mut self,
        _: &ResetColumnWidths,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.columns.widths = ColumnWidths::default();
        cx.emit(PanelEvent::Changed);
        cx.notify();
    }

    /// Set the width of `column` (`None` is the name), `None` for automatic.
    fn set_column_width(
        &mut self,
        column: Option<Column>,
        width: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        self.columns.widths.set(column, width);
        cx.emit(PanelEvent::Changed);
        cx.notify();
    }

    /// A column edge was dragged to `x`. The first drag fixes the name's
    /// width as it is: from then on the list keeps its width, so the edge
    /// follows the mouse, and scrolls sideways when it is wider than the panel.
    fn resize_column(&mut self, x: Pixels, window: &Window, cx: &mut Context<Self>) {
        let Some(resize) = self.column_resize else {
            return;
        };
        let rem = window.rem_size();
        if self.columns.widths.name.is_none() {
            let name = self.name_head_width.get();
            self.columns.widths.set(None, Some(name / rem));
        }
        let width = (resize.start_width + (x - resize.start_x)) / rem;
        self.set_column_width(resize.column, Some(width), cx);
    }

    // ----- loading -------------------------------------------------------

    /// Read `path` on the background executor and apply the result unless a
    /// newer load has been started in the meantime.
    fn load(&mut self, path: Location, select: Option<Location>, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        if path.is_roots() {
            let roots = platform::roots();
            if roots.len() == 1 {
                // A single root (Unix): the roots listing would be pointless.
                let root = roots
                    .into_iter()
                    .next()
                    .unwrap_or_else(platform::default_root);
                return self.load(Location::Local(root), select, cx);
            }
            self.state.loading = false;
            self.state.set_entries(path, read_roots(), select.as_ref());
            self.sync_watch();
            self.scroll_to_cursor();
            cx.emit(PanelEvent::Changed);
            cx.notify();
            return;
        }
        // A remote directory needs its connection first; the grid reloads the
        // panel once the connection reports a change.
        if let Some(conn) = path.conn().cloned() {
            use crate::connections::Status;
            match crate::connections::ensure(&conn, cx) {
                Status::Connected => {}
                Status::Failed(err) => {
                    self.state.loading = false;
                    self.state.path = path;
                    self.state.error = Some(format!("{conn}: {err}"));
                    cx.notify();
                    return;
                }
                _ => {
                    self.state.loading = true;
                    self.state.path = path;
                    self.state.error = None;
                    cx.notify();
                    return;
                }
            }
        }
        self.state.loading = true;
        self.measure_free_space(&path, cx);
        let opts = ReadOptions {
            show_hidden: self.state.show_hidden,
            sort: self.state.sort,
        };
        let read_path = path.clone();
        let expanded = self.state.expanded.clone();
        let task = cx.background_spawn(async move {
            read_tree(&read_path, opts, &expanded).map_err(|err| {
                // A network share that wants other credentials: what to log in to.
                let login = read_path
                    .as_local()
                    .and_then(crate::network::login_target)
                    .filter(|_| cfg!(windows) && crate::network::is_login_error(&err));
                (err.to_string(), login)
            })
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |panel, cx| {
                if panel.generation != generation {
                    return;
                }
                panel.state.loading = false;
                match result {
                    Ok(entries) => {
                        // A refresh (files changing while a copy runs)
                        // leaves the view where the user scrolled it.
                        let refresh = select.is_none() && panel.state.path == path;
                        let anchor = refresh.then(|| panel.view_anchor()).flatten();
                        panel
                            .state
                            .set_entries(path.clone(), entries, select.as_ref());
                        panel.sync_treemap(cx);
                        if refresh && let Some((treemap, _)) = &panel.treemap {
                            let (entries, hidden) =
                                (&panel.state.all_entries, panel.state.show_hidden);
                            treemap.update(cx, |treemap, cx| {
                                treemap.listing_changed(&path, entries, hidden, cx)
                            });
                        }
                        if let Some(anchor) = anchor {
                            panel.keep_view_anchor(anchor);
                        } else if !refresh {
                            panel.scroll_to_cursor();
                        }
                        cx.emit(PanelEvent::Changed);
                    }
                    Err((err, login)) => {
                        panel.state.error = Some(format!("{}: {err}", path.display()));
                        if let Some(target) = login
                            && panel.login_asked.as_ref() != Some(&target)
                        {
                            panel.login_asked = Some(target.clone());
                            panel.log_in(target, path, select, cx);
                        }
                    }
                }
                panel.sync_watch();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Measure the free space on `path`'s disk in the background, beside the
    /// listing: `statvfs` on a network share waits for the server, which a
    /// render must never do. One measurement per directory at a time, so a
    /// slow server does not pile them up.
    fn measure_free_space(&mut self, path: &Location, cx: &mut Context<Self>) {
        let Some(dir) = path.as_local().map(Path::to_path_buf) else {
            return;
        };
        if self.free_task.as_ref().is_some_and(|(d, _)| *d == dir) {
            return;
        }
        let measure = cx.background_spawn({
            let dir = dir.clone();
            async move { platform::free_space(&dir) }
        });
        let task = cx.spawn({
            let dir = dir.clone();
            async move |this, cx| {
                let free = measure.await;
                this.update(cx, |panel, cx| {
                    panel.free_task = None;
                    panel.free_space = free.map(|bytes| (dir, bytes));
                    cx.notify();
                })
                .ok();
            }
        });
        self.free_task = Some((dir, task));
    }

    /// Ask for credentials to the network share `target` in Windows' own
    /// dialog and load `path` again once connected.
    #[cfg(windows)]
    fn log_in(
        &mut self,
        target: String,
        path: Location,
        select: Option<Location>,
        cx: &mut Context<Self>,
    ) {
        let Some(hwnd) = self.hwnd else {
            return;
        };
        let generation = self.generation;
        // The dialog's modal loop runs outside this update, where GPUI's
        // window procedure can borrow the app as usual.
        cx.spawn(async move |this, cx| {
            let result = crate::network::log_in(hwnd, &target);
            this.update(cx, |panel, cx| {
                // Elsewhere by now: nothing to reload.
                if panel.generation != generation {
                    return;
                }
                match result {
                    Ok(()) => panel.load(path, select, cx),
                    Err(err) if crate::network::is_cancelled(&err) => {}
                    Err(err) => {
                        panel.state.error = Some(format!("{target}: {err}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }
    #[cfg(not(windows))]
    fn log_in(&mut self, _: String, _: Location, _: Option<Location>, _: &mut Context<Self>) {}

    /// Watch the directory shown (and the expanded subdirectories) so the
    /// listing follows changes made elsewhere. Remote locations are not
    /// watched.
    fn sync_watch(&mut self) {
        let mut wanted: Vec<PathBuf> = Vec::new();
        if let Some(dir) = self.state.path.as_local() {
            wanted.push(dir.to_path_buf());
        }
        // The trash changes in its `files` directories (known once listed).
        if self.state.path == Location::Trash {
            wanted.extend(crate::vfs::trash::watch_dirs());
        }
        wanted.extend(
            self.state
                .expanded
                .iter()
                .filter_map(|loc| loc.as_local().map(Path::to_path_buf)),
        );
        for old in &self.watched {
            if !wanted.contains(old) {
                self.watch.unwatch(old);
            }
        }
        for new in &wanted {
            if !self.watched.contains(new) {
                self.watch.watch(new);
            }
        }
        self.watched = wanted;
    }

    /// Whether the panel watches `dir` (its directory, an expanded one or a
    /// directory of the trash).
    pub fn watches(&self, dir: &Path) -> bool {
        self.watched.iter().any(|w| w == dir)
    }

    /// Reload because the directory changed on disk. Not while a recursive
    /// search shows results: it would restart the whole search.
    pub fn refresh_from_disk(&mut self, cx: &mut Context<Self>) {
        if self.search_active() || self.state.loading {
            return;
        }
        self.refresh(None, cx);
    }

    /// Go to `path` (recorded in the history), as if entered from the path bar.
    pub fn navigate_to(&mut self, path: Location, cx: &mut Context<Self>) {
        self.navigate(path, None, cx);
    }

    /// Like [`Self::navigate_to`], with the cursor on `select` once loaded.
    pub fn navigate_to_select(
        &mut self,
        path: Location,
        select: Option<Location>,
        cx: &mut Context<Self>,
    ) {
        self.navigate(path, select, cx);
    }

    /// The columns of the listing: the trash shows where things came from.
    fn shown_columns(&self) -> Vec<Column> {
        self.columns.shown_in(self.state.path == Location::Trash)
    }

    /// Make the panel a picker's: see [`PickMode`].
    pub fn set_pick_mode(&mut self, mode: Option<PickMode>) {
        self.pick = mode;
    }

    /// The caller's file filter (pick mode): names a file must match to be
    /// listed; directories are always shown. Empty lists everything.
    pub fn set_pick_filter(
        &mut self,
        matchers: Vec<crate::fs::filter::Matcher>,
        cx: &mut Context<Self>,
    ) {
        self.state.pick_filter = matchers;
        let select = self.state.current().map(|e| e.location.clone());
        self.state.refilter(select.as_ref());
        cx.notify();
    }

    fn navigate(&mut self, path: Location, select: Option<Location>, cx: &mut Context<Self>) {
        self.login_asked = None;
        if path != self.state.path {
            let current = self.state.path.clone();
            self.state.push_history(current);
            self.state.expanded.clear();
            self.drop_filter(cx);
        }
        self.load(path, select, cx);
    }

    fn open(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.state.current() else {
            return;
        };
        if entry.is_parent {
            self.go_up(cx);
        } else if entry.is_dir() {
            let path = entry.location.clone();
            self.navigate(path, None, cx);
        } else if entry.kind == EntryKind::File
            && self.pick.is_none()
            && crate::vfs::archive::kind_of(&entry.name).is_some()
        {
            // An archive opens as a directory; Shift+Enter hands it to the app.
            let path = Location::archive(entry.location.clone(), "/");
            self.navigate(path, None, cx);
        } else if self.pick.is_some() {
            cx.emit(PanelEvent::Activated(entry.location.clone()));
        } else {
            self.open_with_app(cx);
        }
    }

    /// Open the file under the cursor with the default application.
    fn open_with_app(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.state.current() else {
            return;
        };
        if entry.is_parent || entry.is_dir() {
            return;
        }
        {
            // Remote files are fetched into the cache first, off the UI thread.
            let (name, location) = (entry.name.clone(), entry.location.clone());
            let task = cx.background_spawn(async move {
                crate::vfs::local_copy(&location)
                    .map_err(|e| e.to_string())
                    .and_then(|path| open::that_detached(&path).map_err(|e| e.to_string()))
            });
            cx.spawn(async move |this, cx| {
                if let Err(err) = task.await {
                    this.update(cx, |panel, cx| {
                        panel.state.error = Some(format!("{name}: {err}"));
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        let Some(parent) = self.state.path.parent() else {
            return;
        };
        let select = Some(
            self.state
                .path
                .archive_file()
                .cloned()
                .unwrap_or_else(|| self.state.path.clone()),
        );
        self.navigate(parent, select, cx);
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        if let Some(prev) = self.state.pop_back() {
            self.state.expanded.clear();
            self.drop_filter(cx);
            self.load(prev, None, cx);
        }
    }

    fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(next) = self.state.pop_forward() {
            self.state.expanded.clear();
            self.drop_filter(cx);
            self.load(next, None, cx);
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.refresh(None, cx);
    }

    /// Whether one of the panel's text inputs has the keyboard: list actions
    /// bound to keys the input does not consume (Enter, Space, Insert, …) must
    /// then stay out of the way.
    fn typing(&self, window: &Window, cx: &App) -> bool {
        self.filter_input.focus_handle(cx).is_focused(window)
            || self.path_input.focus_handle(cx).is_focused(window)
    }

    // ----- filter / search -------------------------------------------------

    const SEARCH_LIMIT: usize = 5000;
    const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

    /// A subfolder or content search is what the listing shows.
    fn search_active(&self) -> bool {
        self.state
            .filter
            .as_ref()
            .is_some_and(|f| f.is_search() && !f.matcher().is_all())
    }

    /// Ctrl+F / the magnifier: show the bar and put the caret into it.
    fn open_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.filter.is_none() {
            self.state.filter = Some(Filter::default());
        }
        self.filter_input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    /// Typing in the list starts filtering by what is typed (quick search).
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let m = &keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        let Some(text) = keystroke.key_char.as_deref() else {
            return;
        };
        let mut chars = text.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return;
        };
        if c.is_whitespace() || c.is_control() || !self.focus_handle.is_focused(window) {
            return;
        }
        self.quick_search(text, window, cx);
        cx.stop_propagation();
    }

    fn quick_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.filter.is_none() {
            self.state.filter = Some(Filter::default());
        }
        let value = text.to_string();
        let len = value.len();
        self.filter_input.update(cx, |input, cx| {
            input.set_value(value, window, cx);
            input.focus(window, cx);
            input.set_selected_range(len..len, cx);
        });
        self.on_filter_changed(cx);
        cx.notify();
    }

    /// Esc / the close button: hide the bar and show the plain listing again.
    fn close_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_recursive = self.search_active();
        self.drop_filter(cx);
        self.filter_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if was_recursive {
            self.refresh(None, cx);
        } else {
            self.state.refilter(None);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Forget the filter state without reloading (navigation does its own load).
    fn drop_filter(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        if self.state.filter.take().is_some() {
            self.state.search_truncated = false;
            cx.notify();
        }
    }

    fn on_filter_changed(&mut self, cx: &mut Context<Self>) {
        let query = self.filter_input.read(cx).value().to_string();
        let Some(filter) = self.state.filter.as_mut() else {
            return;
        };
        if filter.query == query {
            return;
        }
        filter.query = query;
        if filter.is_search() {
            self.schedule_search(cx);
        } else {
            self.state.refilter(None);
            self.scroll_to_cursor();
            cx.notify();
        }
    }

    fn toggle_recursive(&mut self, cx: &mut Context<Self>) {
        let Some(filter) = self.state.filter.as_mut() else {
            return;
        };
        filter.recursive = !filter.recursive;
        self.after_filter_mode_change(cx);
    }

    fn toggle_content(&mut self, cx: &mut Context<Self>) {
        let Some(filter) = self.state.filter.as_mut() else {
            return;
        };
        filter.content = !filter.content;
        self.after_filter_mode_change(cx);
    }

    /// Subfolders / Contents flipped: search, or go back to the plain
    /// listing with the live filter applied.
    fn after_filter_mode_change(&mut self, cx: &mut Context<Self>) {
        if self.state.filter.as_ref().is_some_and(Filter::is_search) {
            self.schedule_search(cx);
        } else {
            self.cancel_search();
            let path = self.state.path.clone();
            self.load(path, None, cx);
        }
        cx.notify();
    }

    fn cancel_search(&mut self) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search_debounce = None;
        self.searching = false;
    }

    /// Run the recursive search shortly after the user stops typing.
    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        if !self.search_active() {
            // Empty query: show the plain listing.
            let path = self.state.path.clone();
            self.load(path, None, cx);
            return;
        }
        self.search_debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Self::SEARCH_DEBOUNCE).await;
            this.update(cx, |panel, cx| panel.start_search(cx)).ok();
        }));
    }

    fn start_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_search();
        let Some(filter) = self.state.filter.clone() else {
            return;
        };
        if self.state.path.is_roots() {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        self.searching = true;
        let root = self.state.path.clone();
        let opts = ReadOptions {
            show_hidden: self.state.show_hidden,
            sort: self.state.sort,
        };
        let needle = if filter.content {
            crate::fs::search::Needle::content(&filter.query)
        } else {
            crate::fs::search::Needle::Name(filter.matcher())
        };
        let recursive = filter.recursive;
        let task = cx.background_spawn({
            let root = root.clone();
            async move { search_tree(&root, opts, &needle, recursive, Self::SEARCH_LIMIT, &cancel) }
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let (results, truncated) = task.await;
            this.update(cx, |panel, cx| {
                if panel.generation != generation {
                    return;
                }
                panel.searching = false;
                panel.search_cancel = None;
                let mut entries = Vec::with_capacity(results.len() + 1);
                if let Some(parent) = root.parent() {
                    entries.push(parent_entry(parent));
                }
                entries.extend(results);
                panel.state.search_truncated = truncated;
                panel.state.set_entries(root, entries, None);
                panel.scroll_to_cursor();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn on_open_filter(&mut self, _: &OpenFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.open_filter(window, cx);
    }

    fn on_close_filter(&mut self, _: &CloseFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.close_filter(window, cx);
    }

    /// Ctrl+Shift+F: open the bar if needed and flip the Subfolders toggle.
    fn on_toggle_filter_recursive(
        &mut self,
        _: &ToggleFilterRecursive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.filter.is_none() {
            self.open_filter(window, cx);
        }
        self.toggle_recursive(cx);
    }

    /// Ctrl+Shift+G: open the bar if needed and flip the Contents toggle.
    fn on_toggle_filter_content(
        &mut self,
        _: &ToggleFilterContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.filter.is_none() {
            self.open_filter(window, cx);
        }
        self.toggle_content(cx);
    }

    /// The bar under the header: query input, Subfolders toggle, counts, close.
    fn render_filter_bar(&self, c: &Colors, cx: &mut Context<Self>) -> Option<AnyElement> {
        let filter = self.state.filter.as_ref()?;
        let shown = self.state.item_count();
        let total = self
            .state
            .all_entries
            .iter()
            .filter(|e| !e.is_parent)
            .count();
        let count = if filter.is_search() {
            match (self.state.search_truncated, self.searching) {
                (false, false) => tn!("{n} result", "{n} results", shown),
                (true, false) => tn!("{n} result (limit)", "{n} results (limit)", shown),
                (false, true) => tn!("{n} result · searching…", "{n} results · searching…", shown),
                (true, true) => tn!(
                    "{n} result (limit) · searching…",
                    "{n} results (limit) · searching…",
                    shown
                ),
            }
        } else {
            format!("{shown} / {total}")
        };
        Some(
            h_flex()
                .key_context(PANEL_FILTER_CONTEXT)
                .on_action(cx.listener(Self::on_close_filter))
                .h(rems(1.75))
                .flex_none()
                .px_2()
                .gap_2()
                .bg(c.list_head)
                .border_b_1()
                .border_color(c.border)
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&self.filter_input)
                            .small()
                            .focus_bordered(false)
                            .h(rems(1.375)),
                    ),
                )
                .child(
                    Button::new(("filter-recursive", self.index))
                        .xsmall()
                        .label(t!("Subfolders"))
                        .selected(filter.recursive)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_recursive(cx))),
                )
                .child(
                    Button::new(("filter-content", self.index))
                        .xsmall()
                        .label(t!("Contents"))
                        .selected(filter.content)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_content(cx))),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(c.muted_foreground)
                        .whitespace_nowrap()
                        .child(count),
                )
                .child(
                    Button::new(("filter-close", self.index))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, window, cx| this.close_filter(window, cx))),
                )
                .into_any_element(),
        )
    }

    // ----- path bar ------------------------------------------------------

    /// The path as clickable segments; a click in the space after the last
    /// segment switches to the text editor (same as Ctrl+L).
    fn render_breadcrumbs(&self, active: bool, c: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let path = &self.state.path;
        let crumbs = crumbs_for(path);
        let last = crumbs.len().saturating_sub(1);
        // A local path starts with "/" which needs no separator after it; a
        // connection name does.
        let separator_after_first = crumbs.first().is_some_and(|(label, _)| label != "/");
        let (hover, fg, muted) = (c.list_hover, c.foreground, c.muted_foreground);

        h_flex()
            .id(("crumbs", self.index))
            .flex_1()
            .min_w_0()
            .h_full()
            .text_sm()
            .overflow_x_hidden()
            .children(
                crumbs
                    .into_iter()
                    .enumerate()
                    .flat_map(|(i, (label, target))| {
                        let is_last = i == last;
                        let crumb = div()
                            .id(("crumb", i))
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(if is_last && active { fg } else { muted })
                            .hover(|s| s.bg(hover))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                if target != this.state.path {
                                    this.navigate_to(target.clone(), cx);
                                }
                            }))
                            .child(label);
                        let separator = (!is_last && (i > 0 || separator_after_first))
                            .then(|| div().flex_none().text_color(muted).child("›"));
                        std::iter::once(crumb.into_any_element())
                            .chain(separator.map(|s| s.into_any_element()))
                    }),
            )
            // The empty space after the path: click to type or copy the path.
            .child(
                div()
                    .id(("crumbs-edit", self.index))
                    .flex_1()
                    .min_w(rems(1.))
                    .h_full()
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.edit_path(window, cx))),
            )
            .into_any_element()
    }

    // ----- rubber band selection ------------------------------------------

    fn row_height_rems(&self) -> f32 {
        match self.view {
            ViewMode::Full | ViewMode::Brief | ViewMode::Terminal | ViewMode::Treemap => {
                ROW_HEIGHT_REMS
            }
            ViewMode::Thumbnails => THUMB_ROW_REMS,
        }
    }

    fn row_height(&self, window: &Window) -> Pixels {
        window.rem_size() * self.row_height_rems()
    }

    /// Width of one cell in a grid view; `None` means a full-width row.
    fn cell_width_rems(&self) -> Option<f32> {
        match self.view {
            ViewMode::Full | ViewMode::Terminal | ViewMode::Treemap => None,
            ViewMode::Brief => Some(BRIEF_CELL_REMS),
            ViewMode::Thumbnails => Some(THUMB_CELL_REMS),
        }
    }

    /// How many entries fit in one line at the body's current width.
    fn cells_per_row(&self, window: &Window) -> usize {
        let Some(cell) = self.cell_width_rems() else {
            return 1;
        };
        let width = self.scroll.0.borrow().base_handle.bounds().size.width;
        let cell_px = window.rem_size() * cell;
        if width <= px(0.) || cell_px <= px(0.) {
            1
        } else {
            ((width / cell_px).floor() as usize).max(1)
        }
    }

    fn line_count(&self) -> usize {
        self.state.len().div_ceil(self.per_row.max(1))
    }

    /// Geometry of the list: its bounds and the current scroll offset.
    fn list_geometry(&self) -> (Bounds<Pixels>, Point<Pixels>) {
        let state = self.scroll.0.borrow();
        (state.base_handle.bounds(), state.base_handle.offset())
    }

    /// Index of the entry at window position `pos`, if any.
    fn index_at(&self, pos: Point<Pixels>, window: &Window) -> Option<usize> {
        let (bounds, offset) = self.list_geometry();
        let row_h = self.row_height(window);
        if pos.y < bounds.origin.y || row_h <= px(0.) {
            return None;
        }
        let line = ((pos.y - bounds.origin.y - offset.y) / row_h).floor() as usize;
        let col = match self.cell_width_rems() {
            None => 0,
            Some(w) => {
                let cell = window.rem_size() * w;
                let col = ((pos.x - bounds.origin.x) / cell).floor();
                if col < 0.0 || col as usize >= self.per_row {
                    return None;
                }
                col as usize
            }
        };
        let ix = line * self.per_row.max(1) + col;
        (ix < self.state.len()).then_some(ix)
    }

    /// A press in the body: remember it for a possible rubber band; a plain
    /// press below the last row also clears the marks.
    fn on_body_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        let row = self.index_at(ev.position, window);
        // Marked rows and the cursor row are dragged as files, not rubber-banded.
        let on_marked = row.is_some_and(|ix| self.state.marked.contains(&ix))
            || (row.is_some() && self.press_on_cursor);
        self.press_on_cursor = false;
        self.pending_press = Some((ev.position, ev.modifiers, on_marked));
        let plain = !(ev.modifiers.control || ev.modifiers.shift || ev.modifiers.platform);
        if plain && row.is_none() && !self.state.marked.is_empty() {
            self.state.clear_marks();
        }
        cx.notify();
    }

    /// The rubber band drag moved: grow the rectangle, mark the rows it
    /// crosses, and scroll when the mouse is beyond the list's edge.
    fn on_marquee_move(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.marquee.is_none() {
            let Some((start, modifiers, on_marked)) = self.pending_press.take() else {
                return;
            };
            if on_marked {
                return;
            }
            let additive = modifiers.control || modifiers.shift || modifiers.platform;
            let base = if additive {
                self.state.marked.clone()
            } else {
                Default::default()
            };
            self.marquee = Some(Marquee {
                start,
                current: start,
                base,
            });
        }

        let (bounds, offset) = self.list_geometry();
        let row_h = self.row_height(window);
        // Autoscroll when dragging past the top or bottom edge.
        let edge = px(8.);
        let mut new_offset = offset;
        if position.y < bounds.origin.y + edge {
            new_offset.y = (offset.y + row_h).min(px(0.));
        } else if position.y > bounds.bottom_right().y - edge {
            let max = self.scroll.0.borrow().base_handle.max_offset();
            new_offset.y = (offset.y - row_h).max(-max.y);
        }
        if new_offset != offset {
            self.scroll.0.borrow().base_handle.set_offset(new_offset);
        }
        let offset = new_offset;

        let (start, base) = {
            let Some(marquee) = self.marquee.as_mut() else {
                return;
            };
            marquee.current = position;
            (marquee.start, marquee.base.clone())
        };
        let (top, bottom) = if start.y <= position.y {
            (start.y, position.y)
        } else {
            (position.y, start.y)
        };
        let (left, right) = if start.x <= position.x {
            (start.x, position.x)
        } else {
            (position.x, start.x)
        };
        // Lines whose vertical span intersects the rectangle, and in a grid
        // the columns whose horizontal span does.
        let list_top = bounds.origin.y + offset.y;
        let first_line = ((top - list_top) / row_h).floor().max(0.0) as usize;
        let last_line = ((bottom - list_top) / row_h).floor().max(0.0) as usize;
        let per_row = self.per_row.max(1);
        let cols = match self.cell_width_rems() {
            None => 0..=0,
            Some(w) => {
                let cell = window.rem_size() * w;
                let first = ((left - bounds.origin.x) / cell).floor().max(0.0) as usize;
                let last = ((right - bounds.origin.x) / cell).floor().max(0.0) as usize;
                first.min(per_row - 1)..=last.min(per_row - 1)
            }
        };
        let len = self.state.len();
        let indices = (first_line..=last_line)
            .flat_map(|line| cols.clone().map(move |col| line * per_row + col))
            .filter(|&ix| ix < len);
        self.state.mark_rows(indices, &base);
        let clamped = Point::new(
            position
                .x
                .clamp(bounds.origin.x, bounds.bottom_right().x - px(1.)),
            position
                .y
                .clamp(bounds.origin.y, bounds.bottom_right().y - px(1.)),
        );
        if let Some(ix) = self.index_at(clamped, window) {
            self.state.cursor = ix;
        }
        cx.notify();
    }

    fn end_marquee(&mut self, cx: &mut Context<Self>) {
        self.pending_press = None;
        if self.marquee.take().is_some() {
            cx.notify();
        }
    }

    /// The translucent rectangle drawn over the list while selecting.
    fn render_marquee(&self, color: Hsla) -> Option<AnyElement> {
        let marquee = self.marquee.as_ref()?;
        let (bounds, _) = self.list_geometry();
        let (a, b) = (marquee.start, marquee.current);
        let left = a.x.min(b.x) - bounds.origin.x;
        let top = a.y.min(b.y) - bounds.origin.y;
        let width = (a.x - b.x).abs();
        let height = (a.y - b.y).abs();
        Some(
            div()
                .absolute()
                .left(left)
                .top(top)
                .w(width)
                .h(height)
                .bg(color.alpha(0.15))
                .border_1()
                .border_color(color)
                .into_any_element(),
        )
    }

    // ----- tree view -----------------------------------------------------

    fn toggle_expand(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(path) = self.state.toggle_expanded(ix) {
            let dir = self.state.path.clone();
            self.load(dir, Some(path), cx);
        }
    }

    fn on_expand(&mut self, _: &ExpandEntry, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        if self.view.is_grid() {
            self.state.move_cursor_by(1);
            self.after_cursor_move(cx);
            return;
        }
        let ix = self.state.cursor;
        let Some(entry) = self.state.current().filter(|e| e.is_dir() && !e.is_parent) else {
            return;
        };
        // An expanded directory (in the treemap: any) is gone into; a
        // collapsed one is expanded first.
        if self.view == ViewMode::Treemap || self.state.is_expanded(ix) {
            let path = entry.location.clone();
            self.navigate(path, None, cx);
        } else {
            self.toggle_expand(ix, cx);
        }
    }

    /// Collapse the expanded directory under the cursor, or jump to the
    /// parent row; on a top-level row with nothing to collapse, go up a
    /// directory.
    fn on_collapse(&mut self, _: &CollapseEntry, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        if self.view.is_grid() {
            self.state.move_cursor_by(-1);
            self.after_cursor_move(cx);
            return;
        }
        let ix = self.state.cursor;
        if self.view == ViewMode::Treemap {
            self.go_up(cx);
        } else if self.state.is_expanded(ix) {
            self.toggle_expand(ix, cx);
        } else if let Some(parent) = self.state.parent_index(ix) {
            self.state.move_cursor_to(parent);
            self.after_cursor_move(cx);
        } else {
            self.go_up(cx);
        }
    }

    // ----- path editing --------------------------------------------------

    fn edit_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_path = true;
        let text = self.state.path.display();
        self.path_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    fn confirm_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.path_input.read(cx).value().to_string();
        self.editing_path = false;
        let expanded = expand_path(raw.trim());
        let is_dir = match expanded.as_local() {
            Some(local) => local.is_dir(),
            // Remote paths are checked by the listing itself.
            None => true,
        };
        if is_dir {
            self.navigate(expanded, None, cx);
        } else {
            self.state.error = Some(t!("{path}: not a directory", path = expanded.display()));
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_path = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // ----- cursor helpers ------------------------------------------------

    /// Entries one page up or down: the visible lines times the entries per line.
    fn page_size(&self, window: &Window) -> isize {
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        let row = self.row_height(window);
        let lines = ((height / row).floor() as isize).max(1);
        lines * self.per_row.max(1) as isize
    }

    /// Entries one line up or down (one in the full view).
    fn line_step(&self) -> isize {
        self.per_row.max(1) as isize
    }

    /// The entry at the top of the scrolled view and how far into it the
    /// view starts; `None` at the very top, which stays there.
    fn view_anchor(&self) -> Option<ViewAnchor> {
        let scroll = self.scroll.0.borrow();
        let per_row = self.per_row.max(1);
        let lines = self.state.entries.len().div_ceil(per_row);
        let row_height = scroll.last_item_size?.contents.height / lines.max(1) as f32;
        let top = -scroll.base_handle.offset().y;
        if lines == 0 || row_height <= px(0.) || top <= px(0.) {
            return None;
        }
        let line = (top / row_height).floor() as usize;
        let entry = self.state.entries.get(line * per_row)?;
        Some(ViewAnchor {
            location: entry.location.clone(),
            into: top - row_height * line as f32,
            row_height,
        })
    }

    /// Scroll so that the anchor's entry is where it was: entries added or
    /// removed above it do not move what the user is looking at.
    fn keep_view_anchor(&self, anchor: ViewAnchor) {
        let Some(ix) = self
            .state
            .entries
            .iter()
            .position(|e| e.location == anchor.location)
        else {
            return;
        };
        let line = ix / self.per_row.max(1);
        let handle = &self.scroll.0.borrow().base_handle;
        let x = handle.offset().x;
        handle.set_offset(point(x, -(anchor.row_height * line as f32 + anchor.into)));
    }

    fn scroll_to_cursor(&self) {
        let line = self.state.cursor / self.per_row.max(1);
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
    }

    fn after_cursor_move(&mut self, cx: &mut Context<Self>) {
        self.scroll_to_cursor();
        cx.notify();
    }

    // ----- action handlers ----------------------------------------------

    fn on_cursor_up(&mut self, _: &CursorUp, _: &mut Window, cx: &mut Context<Self>) {
        self.state.move_cursor_by(-self.line_step());
        self.after_cursor_move(cx);
    }
    fn on_cursor_down(&mut self, _: &CursorDown, _: &mut Window, cx: &mut Context<Self>) {
        self.state.move_cursor_by(self.line_step());
        self.after_cursor_move(cx);
    }
    fn on_cursor_page_up(&mut self, _: &CursorPageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.state.move_cursor_by(-self.page_size(window));
        self.after_cursor_move(cx);
    }
    fn on_cursor_page_down(
        &mut self,
        _: &CursorPageDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.move_cursor_by(self.page_size(window));
        self.after_cursor_move(cx);
    }
    fn on_cursor_home(&mut self, _: &CursorHome, _: &mut Window, cx: &mut Context<Self>) {
        self.state.move_cursor_to(0);
        self.after_cursor_move(cx);
    }
    fn on_cursor_end(&mut self, _: &CursorEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.state.move_cursor_to(self.state.last_index());
        self.after_cursor_move(cx);
    }
    fn on_extend_up(&mut self, _: &ExtendUp, _: &mut Window, cx: &mut Context<Self>) {
        self.state.extend_by(-self.line_step());
        self.after_cursor_move(cx);
    }
    fn on_extend_down(&mut self, _: &ExtendDown, _: &mut Window, cx: &mut Context<Self>) {
        self.state.extend_by(self.line_step());
        self.after_cursor_move(cx);
    }
    fn on_extend_page_up(&mut self, _: &ExtendPageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.state.extend_by(-self.page_size(window));
        self.after_cursor_move(cx);
    }
    fn on_extend_page_down(
        &mut self,
        _: &ExtendPageDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.extend_by(self.page_size(window));
        self.after_cursor_move(cx);
    }
    fn on_extend_home(&mut self, _: &ExtendHome, _: &mut Window, cx: &mut Context<Self>) {
        self.state.extend_to(0);
        self.after_cursor_move(cx);
    }
    fn on_extend_end(&mut self, _: &ExtendEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.state.extend_to(self.state.last_index());
        self.after_cursor_move(cx);
    }
    fn on_toggle_mark(&mut self, _: &ToggleMark, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        self.size_dir_at_cursor(cx);
        self.state.toggle_mark(self.state.cursor);
        cx.notify();
    }

    /// Space on a directory also counts its size (a Commander classic),
    /// in the background; the Size column and the footer show it.
    fn size_dir_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.state.current() else {
            return;
        };
        if entry.is_parent || !entry.is_dir() || self.state.dir_sizes.contains_key(&entry.location)
        {
            return;
        }
        let location = entry.location.clone();
        let task = cx.background_spawn({
            let location = location.clone();
            async move {
                crate::vfs::backend_for(&location)
                    .map(|b| crate::ops::count_generic(b.as_ref(), &location).1)
                    .unwrap_or(0)
            }
        });
        cx.spawn(async move |this, cx| {
            let bytes = task.await;
            this.update(cx, |panel, cx| {
                panel.state.dir_sizes.insert(location, bytes);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Mark the entries called `names` (replacing the marks unless `add`);
    /// how many were found.
    pub fn select_names(&mut self, names: &[String], add: bool, cx: &mut Context<Self>) -> usize {
        if !add {
            self.state.clear_marks();
        }
        let mut found = 0;
        for (ix, entry) in self.state.entries.iter().enumerate() {
            if !entry.is_parent && names.iter().any(|n| *n == entry.name) {
                self.state.marked.insert(ix);
                found += 1;
            }
        }
        cx.notify();
        found
    }

    pub fn clear_marks(&mut self, cx: &mut Context<Self>) {
        self.state.clear_marks();
        cx.notify();
    }

    /// Put the cursor on the entry called `name`; whether it was found.
    pub fn set_cursor_to(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        let Some(ix) = self
            .state
            .entries
            .iter()
            .position(|e| !e.is_parent && e.name == name)
        else {
            return false;
        };
        self.state.move_cursor_to(ix);
        self.scroll_to_cursor();
        cx.notify();
        true
    }

    /// Mark or unmark the entries matching `pattern` (glob or substring).
    pub fn mark_pattern(&mut self, pattern: &str, on: bool, cx: &mut Context<Self>) {
        let matcher = crate::fs::filter::Matcher::new(pattern);
        self.state.mark_matching(&matcher, on);
        cx.notify();
    }
    fn on_toggle_mark_and_down(
        &mut self,
        _: &ToggleMarkAndDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.typing(window, cx) {
            return;
        }
        self.size_dir_at_cursor(cx);
        self.state.toggle_mark(self.state.cursor);
        self.state.move_cursor_by(1);
        self.after_cursor_move(cx);
    }
    fn on_mark_all(&mut self, _: &MarkAll, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        self.state.mark_all();
        cx.notify();
    }
    fn on_invert_marks(&mut self, _: &InvertMarks, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        self.state.invert_marks();
        cx.notify();
    }
    fn on_cancel_or_clear(
        &mut self,
        _: &CancelOrClear,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_path {
            self.cancel_edit(window, cx);
        } else if self.state.filter.is_some() {
            self.close_filter(window, cx);
        } else if self.state.error.is_some() {
            self.state.error = None;
            cx.notify();
        } else if !self.state.marked.is_empty() {
            self.state.clear_marks();
            cx.notify();
        } else {
            cx.emit(PanelEvent::CancelRequested);
        }
    }
    fn on_open_with_app(&mut self, _: &OpenWithApp, _: &mut Window, cx: &mut Context<Self>) {
        // A picker only reports choices; it never launches applications.
        if self.pick.is_none() {
            self.open_with_app(cx);
        }
    }

    fn on_open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        self.open(window, cx);
    }
    fn on_go_up(&mut self, _: &GoUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing(window, cx) {
            return;
        }
        self.go_up(cx);
    }
    fn on_go_back(&mut self, _: &GoBack, _: &mut Window, cx: &mut Context<Self>) {
        self.go_back(cx);
    }
    fn on_go_forward(&mut self, _: &GoForward, _: &mut Window, cx: &mut Context<Self>) {
        self.go_forward(cx);
    }
    fn on_edit_path(&mut self, _: &EditPath, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_path {
            self.cancel_edit(window, cx);
        } else {
            self.edit_path(window, cx);
        }
    }
    fn on_toggle_hidden(&mut self, _: &ToggleHidden, _: &mut Window, cx: &mut Context<Self>) {
        self.state.show_hidden = !self.state.show_hidden;
        self.reload(cx);
        cx.emit(PanelEvent::Changed);
    }
    fn on_reload(&mut self, _: &Reload, _: &mut Window, cx: &mut Context<Self>) {
        self.reload(cx);
        if self.view == ViewMode::Treemap
            && let Some((treemap, _)) = &self.treemap
        {
            treemap.update(cx, |treemap, cx| treemap.rescan(cx));
        }
    }

    /// The treemap view, made on first use, showing the panel's directory.
    fn treemap(&mut self, cx: &mut Context<Self>) -> Entity<treemap::Treemap> {
        let treemap = match &self.treemap {
            Some((treemap, _)) => treemap.clone(),
            None => {
                let treemap = cx.new(|_| treemap::Treemap::new());
                let subscription = cx.subscribe(&treemap, |this, _, event, cx| match event {
                    treemap::TreemapEvent::Select(location) => {
                        if let Some(ix) = this
                            .state
                            .entries
                            .iter()
                            .position(|e| !e.is_parent && e.location == *location)
                        {
                            this.state.move_cursor_to(ix);
                            cx.notify();
                        }
                    }
                    treemap::TreemapEvent::Open { dir, select } => {
                        this.navigate_to_select(dir.clone(), select.clone(), cx);
                    }
                });
                self.treemap = Some((treemap.clone(), subscription));
                treemap
            }
        };
        let path = self.state.path.clone();
        let cursor = self
            .state
            .current()
            .filter(|e| !e.is_parent)
            .map(|e| e.name.clone());
        treemap.update(cx, |treemap, cx| {
            treemap.show(&path, cx);
            treemap.set_cursor(cursor, cx);
        });
        treemap
    }

    /// Show the panel's directory in the treemap when that is the view.
    /// Called where the directory or the view changes, not only while
    /// rendering: a map changed during a frame waits for the next one.
    fn sync_treemap(&mut self, cx: &mut Context<Self>) {
        if self.view == ViewMode::Treemap {
            self.treemap(cx);
        }
    }
    fn on_sort_by(&mut self, action: &SortBy, _: &mut Window, cx: &mut Context<Self>) {
        self.sort_by(action.key, cx);
    }
    /// Sort by `key` (the same key again flips the direction) and re-read.
    fn sort_by(&mut self, key: SortKey, cx: &mut Context<Self>) {
        self.state.sort = self.state.sort.toggled(key);
        self.refresh(None, cx);
        cx.emit(PanelEvent::Changed);
    }
    /// Copy the selected paths (or the directory) to the clipboard, one per line.
    fn on_copy_path(&mut self, _: &CopyPath, _: &mut Window, cx: &mut Context<Self>) {
        let mut paths = self.selected_paths();
        if paths.is_empty() {
            paths.push(self.state.path.clone());
        }
        let text = paths
            .iter()
            .map(Location::display)
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
    fn on_open_terminal(&mut self, _: &OpenTerminal, _: &mut Window, cx: &mut Context<Self>) {
        self.open_terminal(cx);
    }

    pub fn open_terminal(&mut self, cx: &mut Context<Self>) {
        if self.state.path.is_roots() {
            return;
        }
        let Some(dir) = self.state.path.as_local() else {
            self.state.error = Some(t!("terminal: not a local directory").into());
            cx.notify();
            return;
        };
        if let Err(err) = platform::open_terminal(dir) {
            self.state.error = Some(t!("terminal: {error}", error = err));
            cx.notify();
        }
    }

    fn on_windows_context_menu(
        &mut self,
        _: &WindowsContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = self.selected_paths();
        self.windows_menu(items, window, cx);
    }
    fn on_windows_folder_menu(
        &mut self,
        _: &WindowsFolderMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.windows_menu(Vec::new(), window, cx);
    }

    /// The Explorer context menu for `items`, or for the directory itself
    /// when there are none.
    #[cfg(windows)]
    fn windows_menu(&mut self, items: Vec<Location>, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.path.is_roots() && items.is_empty() {
            return;
        }
        let local = |l: &Location| l.as_local().map(Path::to_path_buf);
        let (Some(dir), Some(items)) = (
            local(&self.state.path),
            items.iter().map(local).collect::<Option<Vec<_>>>(),
        ) else {
            self.state.error = Some(t!("context menu: not a local file").into());
            cx.notify();
            return;
        };
        let Some(hwnd) = crate::shell_menu::hwnd(window) else {
            return;
        };
        // The menu's modal loop runs outside this update, where GPUI's window
        // procedure can borrow the app as usual.
        cx.spawn(async move |this, cx| {
            if let Err(err) = crate::shell_menu::show(hwnd, &dir, &items) {
                this.update(cx, |this, cx| {
                    this.state.error = Some(t!("context menu: {error}", error = err));
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
    #[cfg(not(windows))]
    fn windows_menu(&mut self, _: Vec<Location>, _: &mut Window, _: &mut Context<Self>) {}

    /// Right-click menu for an entry; actions go to this panel's focus handle.
    fn entry_menu(
        menu: PopupMenu,
        focus: FocusHandle,
        is_parent: bool,
        is_dir: bool,
        is_archive: bool,
    ) -> PopupMenu {
        let menu = menu.action_context(focus);
        if is_parent {
            return menu
                .menu(t!("Go up"), Box::new(GoUp))
                .separator()
                .menu(t!("New folder…"), Box::new(MakeDir))
                .menu(t!("Open terminal here"), Box::new(OpenTerminal))
                .when(cfg!(windows), |menu| {
                    menu.separator()
                        .menu(t!("Windows context menu"), Box::new(WindowsFolderMenu))
                });
        }
        menu.menu(
            if is_dir {
                t!("Open")
            } else if is_archive {
                t!("Browse archive")
            } else {
                t!("Open with default app")
            },
            Box::new(Open),
        )
        .when(is_archive, |menu| {
            menu.menu(t!("Extract…"), Box::new(ExtractArchive))
        })
        .separator()
        .menu(t!("Copy to other panel…"), Box::new(CopyFiles))
        .menu(t!("Move to other panel…"), Box::new(MoveFiles))
        .menu(t!("Rename…"), Box::new(RenameFile))
        .separator()
        .menu(t!("Copy"), Box::new(CopyToClipboard))
        .menu(t!("Cut"), Box::new(CutToClipboard))
        .menu(t!("Paste"), Box::new(PasteFromClipboard))
        .separator()
        .menu(t!("Toggle mark"), Box::new(ToggleMark))
        .menu(t!("Mark all"), Box::new(MarkAll))
        .separator()
        .menu(t!("Move to trash"), Box::new(DeleteFiles))
        .menu(t!("Delete permanently"), Box::new(DeleteFilesPermanently))
        .separator()
        .menu(t!("Copy path"), Box::new(CopyPath))
        .menu(t!("New folder…"), Box::new(MakeDir))
        .menu(t!("Open terminal here"), Box::new(OpenTerminal))
        .when(cfg!(windows), |menu| {
            menu.separator()
                .menu(t!("Windows context menu"), Box::new(WindowsContextMenu))
        })
    }

    /// Right-click menu for an item of the trash.
    fn trash_entry_menu(menu: PopupMenu, focus: FocusHandle, is_dir: bool) -> PopupMenu {
        menu.action_context(focus)
            .menu(
                if is_dir {
                    t!("Open")
                } else {
                    t!("Open with default app")
                },
                Box::new(Open),
            )
            .separator()
            .menu(t!("Restore"), Box::new(RestoreFromTrash))
            .menu(t!("Copy to other panel…"), Box::new(CopyFiles))
            .menu(t!("Move to other panel…"), Box::new(MoveFiles))
            .menu(t!("Copy"), Box::new(CopyToClipboard))
            .separator()
            .menu(t!("Toggle mark"), Box::new(ToggleMark))
            .menu(t!("Mark all"), Box::new(MarkAll))
            .separator()
            .menu(t!("Delete permanently"), Box::new(DeleteFilesPermanently))
            .menu(t!("Empty trash…"), Box::new(EmptyTrash))
            .separator()
            .menu(t!("Copy path"), Box::new(CopyPath))
    }

    /// Right-click menu for the empty part of the panel.
    fn panel_menu(
        menu: PopupMenu,
        focus: FocusHandle,
        sort: Sort,
        view: ViewMode,
        preview: PreviewMode,
    ) -> PopupMenu {
        let menu = menu
            .action_context(focus)
            .menu(t!("Paste"), Box::new(PasteFromClipboard))
            .separator()
            .menu(t!("New folder…"), Box::new(MakeDir))
            .menu(t!("Open terminal here"), Box::new(OpenTerminal))
            .menu(t!("Copy directory path"), Box::new(CopyPath))
            .when(cfg!(windows), |menu| {
                menu.menu(t!("Windows context menu"), Box::new(WindowsFolderMenu))
            })
            .separator()
            .menu(t!("Mark all"), Box::new(MarkAll))
            .menu(t!("Clear marks"), Box::new(CancelOrClear))
            .separator()
            .menu(t!("Filter…"), Box::new(OpenFilter))
            .menu(t!("Edit path…"), Box::new(EditPath))
            .menu(t!("Toggle hidden files"), Box::new(ToggleHidden))
            .menu(t!("Reload"), Box::new(Reload))
            .separator();
        let menu = ViewMode::ALL.iter().fold(menu, |menu, &mode| {
            menu.menu_with_check(mode.menu_label(), mode == view, Box::new(SetView { mode }))
        });
        let menu = Self::preview_items(menu.separator(), preview);
        SortKey::ALL
            .iter()
            .fold(menu.separator(), |menu, &key| {
                menu.menu_with_check(
                    sort_label(sort, key),
                    sort.key == key,
                    Box::new(SortBy { key }),
                )
            })
            .separator()
            .menu(t!("Go up"), Box::new(GoUp))
            .menu(t!("Back"), Box::new(GoBack))
            .menu(t!("Forward"), Box::new(GoForward))
    }

    /// The preview choices (off, bottom, right) of the view menus.
    fn preview_items(menu: PopupMenu, current: PreviewMode) -> PopupMenu {
        PreviewMode::ALL.iter().fold(menu, |menu, &mode| {
            menu.menu_with_check(
                mode.menu_label(),
                mode == current,
                Box::new(SetPreview { mode }),
            )
        })
    }

    /// Right-click menu of the column header: which columns to show, and
    /// back to the default widths once some were dragged.
    fn columns_menu(menu: PopupMenu, focus: FocusHandle, columns: Columns) -> PopupMenu {
        let menu = Column::ALL.iter().filter(|c| c.available()).fold(
            menu.action_context(focus),
            |menu, &column| {
                menu.menu_with_check(
                    column.label(),
                    columns.get(column),
                    Box::new(ToggleColumn { column }),
                )
            },
        );
        if columns.widths.is_auto() {
            menu
        } else {
            menu.separator()
                .menu(t!("Reset column widths"), Box::new(ResetColumnWidths))
        }
    }

    // ----- rendering -----------------------------------------------------

    /// A column header: click sorts by that column (when it can), a second
    /// click flips the direction. The active column is highlighted and shows
    /// an arrow. `None` is the name column, which fills the rest until it is
    /// given a width. The edge on the right is dragged to change the width.
    fn render_column_head(
        &self,
        column: Option<Column>,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sort = self.state.sort;
        let (label, key, right) = match column {
            None => (t!("Name"), Some(SortKey::Name), false),
            Some(col) => (col.label(), col.sort_key(), col.right_aligned()),
        };
        let active = key.is_some() && key == Some(sort.key);
        let id = column.map(|c| c as usize + 1).unwrap_or(0);
        let mut cell = h_flex()
            .id(("column-head", id))
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap_0p5()
            .when_some(key, |cell, key| {
                cell.cursor_pointer()
                    .hover(|s| s.text_color(c.foreground))
                    .on_click(cx.listener(move |this, _, _, cx| this.sort_by(key, cx)))
            });
        if right {
            cell = cell.justify_end();
        }
        if active {
            cell = cell.text_color(c.foreground);
        }
        let arrow = active.then(|| {
            Icon::new(match sort.dir {
                SortDir::Asc => IconName::ChevronUp,
                SortDir::Desc => IconName::ChevronDown,
            })
            .size_3()
            .flex_none()
        });
        let label = div().min_w_0().truncate().child(label);
        // Right-aligned columns put the arrow before the label so the label
        // stays flush with the numbers below it.
        let cell = if right {
            cell.children(arrow).child(label)
        } else {
            cell.child(label).children(arrow)
        };

        let head = div().relative().h_full().flex().flex_row();
        let head = match column {
            Some(col) => head.w(rems(self.columns.width(col))).flex_none(),
            // The name's head has the gaps of the row's mark bar, depth,
            // chevron and icon, so that its width is the name cell's.
            None => {
                let measured = self.name_head_width.clone();
                name_width(&self.columns.widths, head.gap_2())
                    .child(div().flex_none().w(px(3.)))
                    .child(div().flex_none())
                    .child(div().flex_none().w(rems(1.)))
                    .child(div().flex_none().size_4())
                    .child(
                        canvas(
                            move |bounds, _, _| measured.set(bounds.size.width),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
            }
        };
        head.child(cell)
            .child(self.render_column_edge(column, c, cx))
            .into_any_element()
    }

    /// The handle on a column's right edge, over the gap to the next one:
    /// dragging changes the width, a double click sets it back to automatic.
    fn render_column_edge(
        &self,
        column: Option<Column>,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = column.map(|c| c as usize + 1).unwrap_or(0);
        div()
            .id(("column-edge", id))
            .absolute()
            .top_0()
            .bottom_0()
            .right(rems(-0.5))
            .w(rems(0.5))
            .cursor_col_resize()
            .hover(|s| s.bg(c.border))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, _cx| {
                    let rem = window.rem_size();
                    let start_width = match (column, this.columns.widths.name) {
                        (Some(col), _) => rem * this.columns.width(col),
                        (None, Some(name)) => rem * name,
                        (None, None) => this.name_head_width.get(),
                    };
                    this.column_resize = Some(ColumnResize {
                        column,
                        start_x: ev.position.x,
                        start_width,
                    });
                }),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                if ev.click_count() == 2 {
                    this.set_column_width(column, None, cx);
                }
            }))
            .on_drag(ColumnResizeDrag { panel: self.index }, |_, _, _, cx| {
                cx.new(|_| EmptyPreview)
            })
    }

    /// Colours of an entry's row or cell: the cursor gets a strong tint and a
    /// 1px outline in the accent colour, marked entries a yellow tint and
    /// yellow text; rows alternate a faint stripe; cut entries are dimmed.
    fn entry_look(
        &self,
        ix: usize,
        entry: &Entry,
        active: bool,
        zebra: bool,
        c: &Colors,
        cx: &App,
    ) -> EntryLook {
        let is_cursor = ix == self.state.cursor;
        let is_marked = self.state.marked.contains(&ix);
        let is_cut = cx.global::<FileClipboard>().is_cut(&entry.location);
        let (bg, outline) = if is_cursor && active {
            // One colour for the row and its outline, so the two always match.
            (c.list_active_border.alpha(0.22), c.list_active_border)
        } else if is_cursor {
            (
                c.muted_foreground.alpha(0.18),
                c.muted_foreground.alpha(0.5),
            )
        } else if is_marked {
            (c.yellow.alpha(0.16), transparent_black())
        } else if zebra && ix % 2 == 1 {
            (c.list_even, transparent_black())
        } else {
            (transparent_black(), transparent_black())
        };
        let fg = if is_marked { c.yellow } else { c.foreground };
        let fg = if is_cut { fg.alpha(0.5) } else { fg };
        EntryLook {
            is_cursor,
            is_marked,
            dir_size: if entry.is_dir() {
                self.state.dir_sizes.get(&entry.location).copied()
            } else {
                None
            },
            is_cut,
            bg,
            outline,
            fg,
        }
    }

    /// The entry's icon, filling its parent: the desktop's icon for files
    /// when wanted and available, else a generic one (folders always).
    fn entry_icon(&self, entry: &Entry, look: &EntryLook, c: &Colors, cx: &App) -> AnyElement {
        let system_icon = if entry.is_parent
            || entry.is_dir()
            || crate::settings::get(cx).file_icons != FileIcons::System
        {
            None
        } else {
            crate::icons::file_icon(cx, &entry.name)
        };
        match system_icon {
            Some(source) => img(source)
                .size_full()
                .object_fit(ObjectFit::Contain)
                .when(look.is_cut, |i| i.opacity(0.5))
                .into_any_element(),
            None => {
                let icon = if entry.is_parent {
                    Icon::new(IconName::ArrowUp).text_color(c.muted_foreground)
                } else if look.is_marked {
                    Icon::new(if entry.is_dir() {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .text_color(c.yellow)
                } else if entry.is_dir() {
                    Icon::new(IconName::Folder).text_color(c.blue)
                } else {
                    Icon::new(IconName::File).text_color(c.muted_foreground)
                };
                icon.size_full()
                    .when(look.is_cut, |i| i.opacity(0.5))
                    .into_any_element()
            }
        }
    }

    /// Mouse behaviour shared by rows and cells: click / Shift / Ctrl
    /// selection, right-click, dragging marked entries, dropping onto
    /// directories, and the entry's context menu. That menu inherits the
    /// text style of `el`, so the bold of marked entries goes on their
    /// texts, not on `el`.
    fn wire_entry(
        &self,
        el: Stateful<Div>,
        ix: usize,
        entry: &Entry,
        look: &EntryLook,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let drag = (look.is_marked || look.is_cursor).then(|| {
            let marked = self.state.marked.len();
            let single = (!look.is_marked).then(|| entry.location.clone());
            let name = |loc: &Location| loc.file_name().unwrap_or_else(|| loc.display());
            let label = match (&single, marked) {
                (Some(single), _) => name(single),
                (None, 1) => self
                    .state
                    .selected_entries()
                    .first()
                    .map(|e| name(&e.location))
                    .unwrap_or_default(),
                (None, n) => tn!("{n} item", "{n} items", n),
            };
            DragEntries {
                source: cx.weak_entity(),
                single,
                label,
            }
        });
        let drop_bg = c.primary.alpha(0.35);
        let hover_bg = c.list_hover;
        // The cursor and marked entries keep their own colour under the mouse.
        el.when(!look.is_cursor && !look.is_marked, |d| {
            d.hover(move |s| s.bg(hover_bg))
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.focus_handle.focus(window, cx);
                this.press_on_cursor = ix == this.state.cursor;
                if ev.modifiers.shift {
                    // Shift+click marks the range from the cursor to this entry.
                    this.state.extend_to(ix);
                } else if ev.modifiers.control || ev.modifiers.platform {
                    // Ctrl/Cmd+click toggles the mark and moves the cursor.
                    this.state.toggle_mark(ix);
                    this.state.move_cursor_to(ix);
                } else {
                    this.state.move_cursor_to(ix);
                    if ev.click_count >= 2 {
                        this.open(window, cx);
                    }
                }
                cx.notify();
            }),
        )
        // Right-click acts on the clicked entry: move the cursor there first.
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                this.focus_handle.focus(window, cx);
                if !this.state.marked.contains(&ix) {
                    this.state.move_cursor_to(ix);
                }
                cx.notify();
            }),
        )
        // Dragging a marked entry drags all marked entries, the cursor entry
        // drags itself; others bubble to the body and start a rubber band.
        .when_some(drag, |d, drag| {
            d.on_drag(drag, |drag, _offset, _window, cx| {
                let label = drag.label.clone();
                cx.new(|_| DragPreview { label })
            })
        })
        // Directories (and `..`) accept drops into them.
        .when(entry.is_dir(), |d| {
            let dest = entry.location.clone();
            d.drag_over::<DragEntries>(move |style, _, _, _| style.bg(drop_bg))
                .on_drop(cx.listener(move |this, drag: &DragEntries, _window, cx| {
                    cx.stop_propagation();
                    cx.emit(PanelEvent::Dropped {
                        paths: this.dragged_paths(drag, cx),
                        dest: dest.clone(),
                    });
                }))
        })
        .context_menu({
            let focus = self.focus_handle.clone();
            let (is_parent, is_dir) = (entry.is_parent, entry.is_dir());
            let is_archive = entry.kind == EntryKind::File
                && crate::vfs::archive::kind_of(&entry.name).is_some();
            let in_trash = entry.trash.is_some();
            move |menu, _, _| {
                if in_trash {
                    Self::trash_entry_menu(menu, focus.clone(), is_dir)
                } else {
                    Self::entry_menu(menu, focus.clone(), is_parent, is_dir, is_archive)
                }
            }
        })
        .into_any_element()
    }

    /// One line of the list: a full row, or a line of grid cells.
    fn render_line(
        &self,
        line: usize,
        active: bool,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.view.is_grid() {
            return self.render_row(line, active, c, cx);
        }
        let per_row = self.per_row.max(1);
        let start = line * per_row;
        let end = ((line + 1) * per_row).min(self.state.len());
        h_flex()
            .w_full()
            .h(rems(self.row_height_rems()))
            .items_start()
            .children((start..end).map(|ix| self.render_cell(ix, active, c, cx)))
            .into_any_element()
    }

    /// A cell of the brief or thumbnail view.
    fn render_cell(
        &self,
        ix: usize,
        active: bool,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.state.entries.get(ix) else {
            return div().into_any_element();
        };
        let look = self.entry_look(ix, entry, active, false, c, cx);
        let icon = self.entry_icon(entry, &look, c, cx);
        let name = if entry.is_symlink() {
            format!("{} →", entry.name)
        } else {
            entry.name.clone()
        };
        let cell = match self.view {
            ViewMode::Thumbnails => {
                // The preview when it exists (or once it is generated), else
                // a large icon.
                let weak = cx.entity().downgrade();
                let preview: AnyElement = match crate::thumbs::request(cx, entry, weak) {
                    Some(path) => img(path)
                        .size_full()
                        .object_fit(ObjectFit::Contain)
                        .when(look.is_cut, |i| i.opacity(0.5))
                        .into_any_element(),
                    None => div().size(rems(3.)).child(icon).into_any_element(),
                };
                v_flex()
                    .id(("cell", entry_key(entry)))
                    .w(rems(THUMB_CELL_REMS))
                    .h(rems(THUMB_ROW_REMS))
                    .flex_none()
                    .p_1()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .size(rems(THUMB_IMAGE_REMS))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(preview),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .text_center()
                            .truncate()
                            .when(look.is_marked, |d| d.font_weight(FontWeight::BOLD))
                            .child(name),
                    )
            }
            _ => h_flex()
                .id(("cell", entry_key(entry)))
                .w(rems(BRIEF_CELL_REMS))
                .h(rems(ROW_HEIGHT_REMS))
                .flex_none()
                .px_1()
                .gap_1()
                .text_sm()
                .child(div().size_4().flex_none().child(icon))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(look.is_marked, |d| d.font_weight(FontWeight::BOLD))
                        .child(name),
                ),
        };
        let cell = cell
            .bg(look.bg)
            .text_color(look.fg)
            .whitespace_nowrap()
            .border_1()
            .border_color(look.outline)
            .rounded_sm();
        self.wire_entry(cell, ix, entry, &look, c, cx)
    }

    /// A row of the full view.
    fn render_row(
        &self,
        ix: usize,
        active: bool,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.state.entries.get(ix) else {
            return div().h(rems(ROW_HEIGHT_REMS)).into_any_element();
        };
        let look = self.entry_look(ix, entry, active, true, c, cx);
        let icon = self.entry_icon(entry, &look, c, cx);
        let bar = if look.is_marked {
            c.yellow
        } else {
            transparent_black()
        };
        let name = if entry.is_symlink() {
            format!("{} →", entry.name)
        } else {
            entry.name.clone()
        };

        // Directories get a chevron that expands them inline; other rows keep the space.
        let chevron: AnyElement = if !entry.is_parent && entry.is_dir() {
            let expanded = self.state.is_expanded(ix);
            div()
                .id(("chevron", ix))
                .flex_none()
                .w(rems(1.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_color(c.muted_foreground)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        this.toggle_expand(ix, cx);
                    }),
                )
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_3(),
                )
                .into_any_element()
        } else {
            div().flex_none().w(rems(1.)).into_any_element()
        };

        let row = h_flex()
            .id(("row", entry_key(entry)))
            .h(rems(ROW_HEIGHT_REMS))
            .w_full()
            .overflow_hidden()
            .pl_1()
            .pr_2()
            .gap_2()
            .bg(look.bg)
            .text_color(look.fg)
            .text_sm()
            .whitespace_nowrap()
            .border_1()
            .border_color(look.outline)
            .child(
                name_width(&self.columns.widths, h_flex().h_full().gap_2())
                    .when(look.is_marked, |d| d.font_weight(FontWeight::BOLD))
                    .child(div().flex_none().w(px(3.)).h_full().bg(bar))
                    .child(div().flex_none().w(rems(entry.depth as f32)))
                    .child(chevron)
                    .child(div().size_4().flex_none().child(icon))
                    .child(div().flex_1().min_w_0().truncate().child(name)),
            )
            .children(self.shown_columns().into_iter().map(|column| {
                let (text, color) = column_value(column, entry, &look, c);
                div()
                    .w(rems(self.columns.width(column)))
                    .flex_none()
                    .truncate()
                    .when(column.right_aligned(), |d| d.text_right())
                    .when(look.is_marked, |d| d.font_weight(FontWeight::BOLD))
                    .text_color(color)
                    .child(text)
            }));
        self.wire_entry(row, ix, entry, &look, c, cx)
    }
}

/// Per-entry colours shared by rows and cells.
struct EntryLook {
    is_cursor: bool,
    is_marked: bool,
    is_cut: bool,
    /// A directory's size once counted with Space.
    dir_size: Option<u64>,
    bg: Hsla,
    outline: Hsla,
    fg: Hsla,
}

/// Text and colour of a column for `entry`.
/// The id of an entry's row or cell: by the entry, not by its index. GPUI
/// keeps an element's press across frames; keyed by index, a double click
/// that opens a directory left the press on the row now showing a different
/// entry, and that row dragged by itself once it became the cursor.
fn entry_key(entry: &Entry) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entry.location.hash(&mut hasher);
    entry.is_parent.hash(&mut hasher);
    hasher.finish()
}

fn column_value(column: Column, entry: &Entry, look: &EntryLook, c: &Colors) -> (String, Hsla) {
    let muted = c.muted_foreground;
    match column {
        Column::Size => {
            let text = if entry.is_parent {
                String::new()
            } else if entry.is_dir() {
                look.dir_size.map(human_size).unwrap_or_default()
            } else {
                human_size(entry.size)
            };
            (text, look.fg)
        }
        // `<DIR>` for directories, the extension for files (the name keeps it too).
        Column::Kind => {
            if entry.is_parent {
                (String::new(), muted)
            } else if entry.is_dir() {
                ("<DIR>".to_string(), look.fg)
            } else {
                let color = if look.is_marked { look.fg } else { muted };
                (extension(&entry.name).to_string(), color)
            }
        }
        Column::Modified => (entry.modified.map(format_time).unwrap_or_default(), muted),
        Column::Created => (entry.created.map(format_time).unwrap_or_default(), muted),
        Column::Permissions => (
            entry
                .mode
                .filter(|_| !entry.is_parent)
                .map(|mode| format_mode(mode, &entry.kind))
                .unwrap_or_default(),
            muted,
        ),
        Column::Owner => (
            entry
                .uid
                .filter(|_| !entry.is_parent)
                .map(owner_name)
                .unwrap_or_default(),
            muted,
        ),
        Column::Origin => (
            entry
                .trash
                .as_ref()
                .and_then(|t| t.original.parent())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            muted,
        ),
        Column::Deleted => (
            entry
                .trash
                .as_ref()
                .and_then(|t| t.deleted)
                .map(format_time)
                .unwrap_or_default(),
            muted,
        ),
    }
}

/// Expand `~` and turn user input into a location (`conn:/path` is remote).
/// The path as segments for the breadcrumb bar, each with where it leads.
fn crumbs_for(path: &Location) -> Vec<(String, Location)> {
    use std::path::Component;

    let mut crumbs: Vec<(String, Location)> = Vec::new();
    match path {
        Location::Local(local) if platform::is_roots_path(local) => {
            crumbs.push((platform::display_name(local), path.clone()));
        }
        // `\\server\share\…`: the server and the share are crumbs of their own.
        Location::Local(local) if cfg!(windows) && crate::network::server_of(local).is_some() => {
            crumbs = crate::network::crumbs(local)
                .unwrap_or_default()
                .into_iter()
                .map(|(label, path)| (label, Location::Local(path)))
                .collect();
        }
        // Inside a deleted directory: the trash, then the way down from it.
        Location::Local(local)
            if let Some(item) = local.ancestors().find(|a| crate::vfs::trash::is_item(a)) =>
        {
            crumbs.push((t!("Trash##place").to_string(), Location::Trash));
            let mut acc = item.to_path_buf();
            crumbs.push((
                item.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                Location::Local(acc.clone()),
            ));
            if let Ok(rest) = local.strip_prefix(item) {
                for component in rest.components() {
                    acc.push(component.as_os_str());
                    crumbs.push((
                        component.as_os_str().to_string_lossy().into_owned(),
                        Location::Local(acc.clone()),
                    ));
                }
            }
        }
        Location::Local(local) => {
            let mut acc = PathBuf::new();
            for component in local.components() {
                acc.push(component.as_os_str());
                let label = match component {
                    // After a Windows drive prefix: the drive crumb leads to
                    // its root, as `C:` alone is the drive's current directory.
                    Component::RootDir if !crumbs.is_empty() => {
                        if let Some(last) = crumbs.last_mut() {
                            last.1 = Location::Local(acc.clone());
                        }
                        continue;
                    }
                    Component::RootDir => "/".to_string(),
                    other => other.as_os_str().to_string_lossy().into_owned(),
                };
                crumbs.push((label, Location::Local(acc.clone())));
            }
        }
        Location::Remote { conn, path: remote } => {
            // The connection first, then each directory.
            let mut acc = Location::remote(conn.0.clone(), "/");
            crumbs.push((conn.to_string(), acc.clone()));
            for segment in remote.split('/').filter(|s| !s.is_empty()) {
                acc = acc.join(segment);
                crumbs.push((segment.to_string(), acc.clone()));
            }
        }
        Location::Archive {
            archive,
            path: inner,
        } => {
            // The archive file's own crumbs, the last one leading into it.
            crumbs = crumbs_for(archive);
            let mut acc = Location::archive((**archive).clone(), "/");
            if let Some(last) = crumbs.last_mut() {
                last.1 = acc.clone();
            }
            for segment in inner.split('/').filter(|s| !s.is_empty()) {
                acc = acc.join(segment);
                crumbs.push((segment.to_string(), acc.clone()));
            }
        }
        Location::Trash => crumbs.push((t!("Trash##place").to_string(), Location::Trash)),
    }
    crumbs
}

pub fn expand_path(raw: &str) -> Location {
    if raw == "~" {
        Location::Local(crate::config::home_dir())
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        Location::Local(crate::config::home_dir().join(rest))
    } else if raw.is_empty() {
        Location::Local(platform::default_root())
    } else {
        Location::parse(raw)
    }
}

impl Render for FilePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(windows)]
        {
            self.hwnd = crate::shell_menu::hwnd(window);
        }
        self.ensure_terminal(window, cx);
        // The terminal view: the shell instead of the listing, its title in
        // the title bar, and the panel's keys left to the shell.
        let terminal = self
            .terminal
            .as_ref()
            .filter(|_| self.view == ViewMode::Terminal)
            .map(|(terminal, _)| terminal.clone());
        let in_terminal = terminal.is_some();
        let theme = cx.theme();
        let colors = Colors {
            primary: theme.primary,
            list_active_border: theme.list_active_border,
            list_even: theme.list_even,
            muted_foreground: theme.muted_foreground,
            foreground: theme.foreground,
            list_hover: theme.list_hover,
            list_head: theme.list_head,
            border: theme.border,
            yellow: theme.yellow,
            blue: theme.blue,
        };
        let (bg, border, title_bar, list_head, status_bar, danger) = (
            theme.background,
            theme.border,
            theme.title_bar,
            theme.list_head,
            theme.status_bar,
            theme.danger,
        );

        let active = self.focus_handle.contains_focused(window, cx) || self.focus_lent;
        let body_drop_bg = colors.primary.alpha(0.12);
        let marquee_color = colors.primary;
        // Grid geometry follows the body width measured at the last frame.
        self.per_row = self.cells_per_row(window);
        if std::mem::take(&mut self.pending_scroll) {
            self.scroll_to_cursor();
        }
        let count = self.line_count();

        let header: AnyElement = if let Some(terminal) = &terminal {
            let title = terminal.read(cx).title();
            let title = if title.is_empty() {
                self.state.path.display()
            } else {
                title.to_string()
            };
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .text_sm()
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .size_4()
                        .flex_none()
                        .text_color(colors.muted_foreground),
                )
                .child(div().flex_1().min_w_0().truncate().child(title))
                .into_any_element()
        } else if self.editing_path {
            Input::new(&self.path_input)
                .small()
                .focus_bordered(false)
                .h(rems(1.5))
                .into_any_element()
        } else {
            self.render_breadcrumbs(active, &colors, cx)
        };

        let filter_bar = self.render_filter_bar(&colors, cx);
        let footer_text = if self.state.loading || self.searching {
            if self.searching {
                t!("Searching…").to_string()
            } else if let Some(conn) = self.state.path.conn() {
                t!("Connecting to {connection}…", connection = conn)
            } else {
                t!("Loading…").to_string()
            }
        } else if let Some(err) = &self.state.error {
            err.clone()
        } else if self.state.filter.is_some() {
            let total = self
                .state
                .all_entries
                .iter()
                .filter(|e| !e.is_parent)
                .count();
            t!(
                "{marked} / {count} selected · {shown} of {total} shown",
                marked = self.state.marked.len(),
                count = self.state.item_count(),
                shown = self.state.item_count(),
                total = total
            )
        } else {
            let free = self
                .free_space
                .as_ref()
                .filter(|(dir, _)| self.state.path.as_local() == Some(dir.as_path()))
                .map(|(_, bytes)| *bytes);
            let marked = self.state.marked.len();
            let count = self.state.item_count();
            let size = human_size(self.state.marked_bytes());
            match free {
                Some(bytes) => t!(
                    "{marked} / {count} selected · {size} · {free} free",
                    marked = marked,
                    count = count,
                    size = size,
                    free = human_size(bytes)
                ),
                None => t!(
                    "{marked} / {count} selected · {size}",
                    marked = marked,
                    count = count,
                    size = size
                ),
            }
        };
        let footer_color = if self.state.error.is_some() {
            danger
        } else {
            colors.muted_foreground
        };
        let muted_foreground = colors.muted_foreground;
        let show_status_bar = !in_terminal
            && (crate::settings::get(cx).panel_status_bar || self.state.error.is_some());

        // The sideways scrollbar lies over the bottom of the list: room under
        // the last row so it can scroll out from beneath it (as wide as the
        // last frame's list was; a check behind the list catches a change).
        let scrolls_sideways = self.view == ViewMode::Full
            && self.scroll.0.borrow().base_handle.max_offset().x > Pixels::ZERO;
        let row_colors = colors.clone();
        let list = uniform_list(
            ("files", self.index),
            count,
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                range
                    .map(|line| this.render_line(line, active, &row_colors, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        // The full view is as wide as its columns and scrolls sideways.
        .when(self.view == ViewMode::Full, |list| {
            list.with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        })
        .when(scrolls_sideways, |list| list.pb(Scrollbar::width()))
        .flex_1()
        .min_h_0()
        .w_full();

        // The sideways scroll the header follows. The list clamps it only
        // when it is laid out, after the header (to the last frame's limit
        // here): a check behind the list renders again when the header was off.
        let header_offset_x = {
            let handle = &self.scroll.0.borrow().base_handle;
            handle.offset().x.max(-handle.max_offset().x)
        };
        let header_sync = (self.view == ViewMode::Full).then(|| {
            let scroll = self.scroll.clone();
            let panel = cx.entity_id();
            canvas(
                move |_, window, _| {
                    let handle = &scroll.0.borrow().base_handle;
                    if handle.offset().x != header_offset_x
                        || (handle.max_offset().x > Pixels::ZERO) != scrolls_sideways
                    {
                        window.on_next_frame(move |_, cx| cx.notify(panel));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_0()
        });

        // The column header belongs to the full view only.
        let column_header = if self.view == ViewMode::Full {
            let heads: Vec<AnyElement> = std::iter::once(None)
                .chain(self.shown_columns().into_iter().map(Some))
                .map(|column| self.render_column_head(column, &colors, cx))
                .collect();
            // The heads follow the rows: the same padding and border, and the
            // list's sideways scroll, which also widens the rows.
            let width = self.list_geometry().0.size.width;
            let heads = h_flex()
                .h_full()
                .pl_1()
                .pr_2()
                .gap_2()
                .border_x_1()
                .border_color(transparent_black())
                .children(heads);
            let heads = if header_offset_x < px(0.) && width > px(0.) {
                heads
                    .flex_none()
                    .ml(header_offset_x)
                    .w(width - header_offset_x)
            } else {
                heads.w_full()
            };
            Some(
                h_flex()
                    .id(("column-header", self.index))
                    .h(rems(1.375))
                    .overflow_hidden()
                    .flex_none()
                    .bg(list_head)
                    .border_b_1()
                    .border_color(border)
                    .text_xs()
                    .whitespace_nowrap()
                    .text_color(muted_foreground)
                    .child(heads)
                    .on_drag_move(cx.listener(
                        |this, ev: &DragMoveEvent<ColumnResizeDrag>, window, cx| {
                            if ev.drag(cx).panel == this.index {
                                this.resize_column(ev.event.position.x, window, cx);
                            }
                        },
                    ))
                    .context_menu({
                        let focus = self.focus_handle.clone();
                        let columns = self.columns;
                        move |menu, _, _| Self::columns_menu(menu, focus.clone(), columns)
                    }),
            )
        } else {
            None
        };

        v_flex()
            .id(("panel", self.index))
            .key_context(if in_terminal {
                TERMINAL_PANEL_CONTEXT
            } else {
                PANEL_CONTEXT
            })
            .track_focus(&self.focus_handle)
            .when(!in_terminal, |panel| {
                panel.on_key_down(cx.listener(Self::on_key_down))
            })
            .on_action(cx.listener(Self::on_cursor_up))
            .on_action(cx.listener(Self::on_cursor_down))
            .on_action(cx.listener(Self::on_cursor_page_up))
            .on_action(cx.listener(Self::on_cursor_page_down))
            .on_action(cx.listener(Self::on_cursor_home))
            .on_action(cx.listener(Self::on_cursor_end))
            .on_action(cx.listener(Self::on_extend_up))
            .on_action(cx.listener(Self::on_extend_down))
            .on_action(cx.listener(Self::on_extend_page_up))
            .on_action(cx.listener(Self::on_extend_page_down))
            .on_action(cx.listener(Self::on_extend_home))
            .on_action(cx.listener(Self::on_extend_end))
            .on_action(cx.listener(Self::on_toggle_mark))
            .on_action(cx.listener(Self::on_toggle_mark_and_down))
            .on_action(cx.listener(Self::on_mark_all))
            .on_action(cx.listener(Self::on_invert_marks))
            .on_action(cx.listener(Self::on_cancel_or_clear))
            .on_action(cx.listener(Self::on_open))
            .on_action(cx.listener(Self::on_open_with_app))
            .on_action(cx.listener(Self::on_go_up))
            .on_action(cx.listener(Self::on_go_back))
            .on_action(cx.listener(Self::on_go_forward))
            .on_action(cx.listener(Self::on_edit_path))
            .on_action(cx.listener(Self::on_toggle_hidden))
            .on_action(cx.listener(Self::on_reload))
            .on_action(cx.listener(Self::on_sort_by))
            .on_action(cx.listener(Self::on_copy_path))
            .on_action(cx.listener(Self::on_open_terminal))
            .when(cfg!(windows), |panel| {
                panel
                    .on_action(cx.listener(Self::on_windows_context_menu))
                    .on_action(cx.listener(Self::on_windows_folder_menu))
            })
            .on_action(cx.listener(Self::on_expand))
            .on_action(cx.listener(Self::on_collapse))
            .on_action(cx.listener(Self::on_open_filter))
            .on_action(cx.listener(Self::on_toggle_filter_recursive))
            .on_action(cx.listener(Self::on_toggle_filter_content))
            .on_action(cx.listener(Self::on_set_view))
            .on_action(cx.listener(Self::on_set_preview))
            .on_action(cx.listener(Self::on_cycle_preview))
            .on_action(cx.listener(Self::on_toggle_column))
            .on_action(cx.listener(Self::on_reset_column_widths))
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(bg)
            // Inset the highlight so the resize dividers (and the window edge)
            // cannot cover it; inactive panels show no extra border.
            .p(px(2.))
            .child(
                v_flex()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .border_1()
                    // The same colour as the cursor row's outline.
                    .border_color(if active || self.highlighted {
                        colors.list_active_border
                    } else {
                        transparent_black()
                    })
                    .child(
                        h_flex()
                            .h(rems(1.875))
                            .flex_none()
                            .px_2()
                            .gap_2()
                            .bg(title_bar)
                            .border_b_1()
                            .border_color(border)
                            .when(!in_terminal, |bar| {
                                bar.child(
                                    h_flex()
                                        .flex_none()
                                        .gap_0p5()
                                        .child(
                                            Button::new(("nav-back", self.index))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::ArrowLeft)
                                                .disabled(self.state.history.is_empty())
                                                .on_click(
                                                    cx.listener(|this, _, _, cx| this.go_back(cx)),
                                                ),
                                        )
                                        .child(
                                            Button::new(("nav-forward", self.index))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::ArrowRight)
                                                .disabled(self.state.forward.is_empty())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.go_forward(cx)
                                                })),
                                        ),
                                )
                            })
                            .child(header)
                            .when(!in_terminal && !self.state.path.is_roots(), |d| {
                                let path = self.state.path.clone();
                                let is_favorite =
                                    crate::settings::get(cx).favorites.contains(&path);
                                d.child(
                                    Button::new(("favorite", self.index))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Star)
                                        .selected(is_favorite)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(PanelEvent::ToggleFavorite(path.clone()));
                                        })),
                                )
                            })
                            .when(!in_terminal, |bar| {
                                bar.child(
                                    Button::new(("search", self.index))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Search)
                                        .selected(self.state.filter.is_some())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if this.state.filter.is_some() {
                                                this.close_filter(window, cx);
                                            } else {
                                                this.open_filter(window, cx);
                                            }
                                        })),
                                )
                            })
                            .child(
                                Button::new(("view", self.index))
                                    .ghost()
                                    .xsmall()
                                    .icon(self.view.icon())
                                    .dropdown_menu({
                                        let focus = self.focus_handle.clone();
                                        let current = self.view;
                                        let preview = self.preview;
                                        move |menu, _, _| {
                                            let menu = ViewMode::ALL.iter().fold(
                                                menu.action_context(focus.clone()),
                                                |menu, &mode| {
                                                    menu.menu_with_check(
                                                        mode.label(),
                                                        mode == current,
                                                        Box::new(SetView { mode }),
                                                    )
                                                },
                                            );
                                            Self::preview_items(menu.separator(), preview)
                                        }
                                    }),
                            ),
                    )
                    .children(filter_bar.filter(|_| !in_terminal))
                    .child(match terminal {
                        Some(terminal) => div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(terminal)
                            .into_any_element(),
                        None if self.view == ViewMode::Treemap => div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(self.treemap(cx))
                            .into_any_element(),
                        None => self.with_preview(
                            column_header,
                            div()
                                .id(("panel-body", self.index))
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .flex()
                                .flex_col()
                                .child(list)
                                .child(
                                    if self.view == ViewMode::Full {
                                        Scrollbar::new(&self.scroll)
                                    } else {
                                        Scrollbar::vertical(&self.scroll)
                                    }
                                    .viewport_from_layout(),
                                )
                                .children(header_sync)
                                .children(self.render_marquee(marquee_color))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(Self::on_body_mouse_down),
                                )
                                // Always offered: a body that drops its drag
                                // listener between a press and the release
                                // keeps GPUI's press pending, and the next move
                                // starts an invisible drag that swallows hover
                                // and the next click. A press on a marked or
                                // cursor row starts the row's file drag first,
                                // and `on_marquee_move` ignores it.
                                .on_drag(MarqueeDrag { panel: self.index }, |_, _, _, cx| {
                                    cx.new(|_| EmptyPreview)
                                })
                                .on_drag_move(cx.listener(
                                    |this, ev: &DragMoveEvent<MarqueeDrag>, window, cx| {
                                        if ev.drag(cx).panel == this.index {
                                            this.on_marquee_move(ev.event.position, window, cx);
                                        }
                                    },
                                ))
                                // A plain click (no drag) must not leave a press behind.
                                .on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _window, _cx| this.pending_press = None),
                                )
                                .on_drop(cx.listener(|this, _: &MarqueeDrag, _window, cx| {
                                    this.end_marquee(cx);
                                }))
                                .on_mouse_up_out(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _window, cx| this.end_marquee(cx)),
                                )
                                .drag_over::<DragEntries>(move |style, _, _, _| {
                                    style.bg(body_drop_bg)
                                })
                                .on_drop(cx.listener(|this, drag: &DragEntries, _window, cx| {
                                    cx.emit(PanelEvent::Dropped {
                                        paths: this.dragged_paths(drag, cx),
                                        dest: this.state.path.clone(),
                                    });
                                }))
                                .context_menu({
                                    let focus = self.focus_handle.clone();
                                    let sort = self.state.sort;
                                    let view = self.view;
                                    let preview = self.preview;
                                    let in_trash = self.state.path == Location::Trash;
                                    move |menu, _, _| {
                                        let menu = if in_trash {
                                            menu.action_context(focus.clone())
                                                .menu(t!("Empty trash…"), Box::new(EmptyTrash))
                                                .separator()
                                        } else {
                                            menu
                                        };
                                        Self::panel_menu(menu, focus.clone(), sort, view, preview)
                                    }
                                }),
                            window,
                            cx,
                        ),
                    })
                    // Errors are only reported here, so they show even with the
                    // status bars turned off.
                    .when(show_status_bar, |panel| {
                        panel.child(
                            h_flex()
                                .h(rems(1.375))
                                .flex_none()
                                .px_2()
                                .bg(status_bar)
                                .border_t_1()
                                .border_color(border)
                                .text_xs()
                                .text_color(footer_color)
                                .child(div().flex_1().min_w_0().truncate().child(footer_text)),
                        )
                    }),
            )
    }
}

/// The name column, with its icon, keeps this width in a narrow panel (a
/// preview beside the list); the list scrolls sideways instead.
const NAME_MIN_REMS: f32 = 12.;

/// The name cell's width, in a row and in the header: the dragged one, or
/// the rest of the row. A zero basis, so that a long name never widens the
/// list (it is measured for sideways scrolling).
fn name_width<E: Styled>(widths: &ColumnWidths, cell: E) -> E {
    match widths.name {
        Some(width) => cell.w(rems(width)).flex_none(),
        None => cell.flex_1().w_0().min_w(rems(NAME_MIN_REMS)),
    }
}

/// The preview's share of the panel, within reason.
fn clamp_preview_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(0.1, 0.9)
    } else {
        0.4
    }
}

/// Menu label like "Sort by size (ascending)" for `key`; the direction
/// shows on the current key only.
fn sort_label(sort: Sort, key: SortKey) -> &'static str {
    let dir = (sort.key == key).then_some(sort.dir);
    match (key, dir) {
        (SortKey::Name, None) => t!("Sort by name"),
        (SortKey::Name, Some(SortDir::Asc)) => t!("Sort by name (ascending)"),
        (SortKey::Name, Some(SortDir::Desc)) => t!("Sort by name (descending)"),
        (SortKey::Size, None) => t!("Sort by size"),
        (SortKey::Size, Some(SortDir::Asc)) => t!("Sort by size (ascending)"),
        (SortKey::Size, Some(SortDir::Desc)) => t!("Sort by size (descending)"),
        (SortKey::Type, None) => t!("Sort by type"),
        (SortKey::Type, Some(SortDir::Asc)) => t!("Sort by type (ascending)"),
        (SortKey::Type, Some(SortDir::Desc)) => t!("Sort by type (descending)"),
        (SortKey::Modified, None) => t!("Sort by modified"),
        (SortKey::Modified, Some(SortDir::Asc)) => t!("Sort by modified (ascending)"),
        (SortKey::Modified, Some(SortDir::Desc)) => t!("Sort by modified (descending)"),
        (SortKey::Created, None) => t!("Sort by created"),
        (SortKey::Created, Some(SortDir::Asc)) => t!("Sort by created (ascending)"),
        (SortKey::Created, Some(SortDir::Desc)) => t!("Sort by created (descending)"),
        (SortKey::Deleted, None) => t!("Sort by deletion date"),
        (SortKey::Deleted, Some(SortDir::Asc)) => t!("Sort by deletion date (ascending)"),
        (SortKey::Deleted, Some(SortDir::Desc)) => t!("Sort by deletion date (descending)"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Location, PathBuf, crumbs_for};

    #[test]
    fn crumbs_of_a_unix_path_start_at_the_root() {
        let crumbs = crumbs_for(&Location::Local(PathBuf::from("/home/user")));
        let labels: Vec<&str> = crumbs.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["/", "home", "user"]);
        assert_eq!(crumbs[0].1, Location::Local(PathBuf::from("/")));
    }

    #[cfg(windows)]
    #[test]
    fn the_drive_crumb_leads_to_the_drive_root() {
        let crumbs = crumbs_for(&Location::Local(PathBuf::from(r"C:\Users\user")));
        let labels: Vec<&str> = crumbs.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["C:", "Users", "user"]);
        assert_eq!(crumbs[0].1, Location::Local(PathBuf::from(r"C:\")));
    }
}
