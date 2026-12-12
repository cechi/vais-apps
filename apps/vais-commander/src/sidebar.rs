//! The left sidebar: system places (home, user folders, root, mounted
//! volumes, network drives and servers on Windows). Clicking a place navigates the active panel there. More kinds of
//! sidebar content can be added later.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::fs::format::human_size;
use crate::platform;
use crate::ui::{h_flex, v_flex};
use crate::vfs::Location;

pub enum SidebarEvent {
    /// Navigate the active panel to this directory.
    Open(Location),
    /// Open a new tab from the saved layout with this index.
    OpenLayout(usize),
    /// Drop a bookmarked directory.
    RemoveFavorite(Location),
    /// Drop a saved layout.
    RemoveLayout(usize),
    /// Ask for a new name for a favorite.
    RenameFavorite(FavoriteId),
    /// Ask for a colour tag for a favorite.
    ColorFavorite(FavoriteId),
    /// Put the favorite at `from` at position `to` of its list (the
    /// directories or the saved layouts).
    MoveFavorite {
        layout: bool,
        from: usize,
        to: usize,
    },
    /// Drop a visited server from the Network group.
    ForgetServer(String),
    /// Open the connection manager.
    ManageConnections,
    /// A group was folded or unfolded (worth saving).
    Changed,
}

/// A favorite being dragged to another position of its list.
struct DragFavorite {
    layout: bool,
    index: usize,
}

struct FavoriteDragPreview {
    name: SharedString,
}

impl Render for FavoriteDragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(theme.sidebar_accent)
            .text_color(theme.sidebar_accent_foreground)
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .child(self.name.clone())
    }
}

/// One of the user's own favorites: a bookmarked directory or a saved layout
/// (by its index in the workspace's list).
#[derive(Clone, Debug)]
pub enum FavoriteId {
    Path(Location),
    Layout(usize),
}

#[derive(Clone)]
pub struct Place {
    pub name: String,
    pub path: Location,
    pub icon: Lucide,
    /// Muted text after the name (the parent of a recent directory).
    pub detail: Option<String>,
    /// A saved layout (index into the workspace's list) instead of a directory.
    pub layout: Option<usize>,
    /// A favorite the context menu can remove.
    pub removable: bool,
    /// A colour tag, drawn as a thick left border (saved layouts).
    pub color: Option<Hsla>,
}

/// The trash, last in Places whether or not the system places show: its
/// own listing where the trash can be read (Linux, Windows), the `~/.Trash`
/// directory on macOS.
fn trash_place() -> Option<Place> {
    let path = if crate::vfs::trash::SUPPORTED {
        Location::Trash
    } else {
        Location::Local(crate::vfs::trash::macos_dir()?)
    };
    Some(Place {
        name: t!("Trash##place").to_string(),
        path,
        icon: Lucide::Trash,
        detail: None,
        layout: None,
        removable: false,
        color: None,
    })
}

/// How often the free space of the volumes is read again (it falls during a
/// copy, grows after a delete).
const FREE_SPACE_POLL: Duration = Duration::from_secs(10);

/// The colour of a volume's used part goes from green through yellow
/// (this much in use) to red (from this much on).
const HALF_FULL: f32 = 0.6;
const ALMOST_FULL: f32 = 0.9;

/// How many recently visited directories the sidebar lists.
pub const RECENT_LIMIT: usize = 10;

pub struct Sidebar {
    places: Vec<Place>,
    /// Bookmarked directories (Ctrl+D), listed after the user folders.
    favorites: Vec<Place>,
    /// Saved layouts, after the bookmarked directories.
    layouts: Vec<Place>,
    volumes: Vec<Place>,
    /// Mapped network drives (Windows), first in the Network group.
    network_drives: Vec<Place>,
    /// Servers visited through `\\server` paths (Windows), after them.
    servers: Vec<Place>,
    recent: Vec<Place>,
    connections: Vec<Place>,
    /// Directory of the active panel, highlighted when it is a listed place.
    current: Option<Location>,
    /// Scroll position of the places list, for its scrollbar.
    scroll: ScrollHandle,
    /// Titles of the folded groups.
    collapsed: Vec<String>,
    /// Whether the Favorites group lists the system places (home, Desktop…).
    system_places: bool,
    /// Whether the Connections group is shown (not in the portal picker).
    show_connections: bool,
    /// Free bytes on the volumes and network drives, read in the background.
    free: HashMap<Location, platform::DiskSpace>,
    /// Volumes whose free space is being read (a stuck network mount must
    /// not pile up readers).
    measuring: HashSet<Location>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(collapsed: Vec<String>, system_places: bool, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            places: Vec::new(),
            favorites: Vec::new(),
            layouts: Vec::new(),
            volumes: Vec::new(),
            network_drives: Vec::new(),
            servers: Vec::new(),
            recent: Vec::new(),
            connections: Vec::new(),
            current: None,
            scroll: ScrollHandle::new(),
            collapsed,
            system_places,
            show_connections: true,
            free: HashMap::new(),
            measuring: HashSet::new(),
        };
        this.refresh();
        cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |this, cx| this.measure_free_space(cx))
                    .is_err()
                {
                    return;
                }
                cx.background_executor().timer(FREE_SPACE_POLL).await;
            }
        })
        .detach();
        this
    }

    /// Read the free space of the volumes and network drives off the UI
    /// thread (a network share can take a while to answer). An automounted
    /// volume is read once when it turns up mounted and then only while the
    /// active panel is on it: polling it would keep it mounted for good.
    fn measure_free_space(&mut self, cx: &mut Context<Self>) {
        for place in self.volumes.iter().chain(&self.network_drives) {
            let Some(path) = place.path.as_local().map(|p| p.to_path_buf()) else {
                continue;
            };
            if !self.measuring.insert(place.path.clone()) {
                continue;
            }
            let known = self.free.contains_key(&place.path);
            let in_use = self
                .current
                .as_ref()
                .and_then(|c| c.as_local())
                .is_some_and(|c| c.starts_with(&path));
            let location = place.path.clone();
            cx.spawn(async move |this, cx| {
                // None: leave the last value.
                let free: Option<Option<platform::DiskSpace>> = cx
                    .background_spawn(async move {
                        match platform::volume_state(&path) {
                            platform::VolumeState::Unmounted => Some(None),
                            platform::VolumeState::Automounted if known && !in_use => None,
                            _ => Some(platform::disk_space(&path)),
                        }
                    })
                    .await;
                this.update(cx, |this, cx| {
                    this.measuring.remove(&location);
                    let changed = match free {
                        None => false,
                        Some(Some(space)) => this.free.insert(location, space) != Some(space),
                        Some(None) => this.free.remove(&location).is_some(),
                    };
                    if changed {
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    /// Hide the Connections group and the trash (the portal picker returns
    /// local paths only).
    pub fn set_show_connections(&mut self, show: bool) {
        self.show_connections = show;
    }

    /// Show or hide the system places at the top of the Favorites group.
    pub fn set_system_places(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.system_places != show {
            self.system_places = show;
            self.refresh();
            cx.notify();
        }
    }

    /// Re-read user folders and mounts (cheap; called when the sidebar opens).
    pub fn refresh(&mut self) {
        self.places = if self.system_places {
            platform::user_places()
                .into_iter()
                .map(|(name, path, icon)| Place {
                    name,
                    path: Location::Local(path),
                    icon: icon.into(),
                    detail: None,
                    layout: None,
                    removable: false,
                    color: None,
                })
                .collect()
        } else {
            Vec::new()
        };
        self.volumes = platform::volumes()
            .into_iter()
            .map(|(name, path)| Place {
                name,
                path: Location::Local(path),
                icon: IconName::HardDrive.into(),
                detail: None,
                layout: None,
                removable: false,
                color: None,
            })
            .collect();
        self.network_drives = platform::network_drives()
            .into_iter()
            .map(|(root, share)| Place {
                name: root.to_string_lossy().into_owned(),
                path: Location::Local(root),
                icon: IconName::Network.into(),
                detail: share,
                layout: None,
                removable: false,
                color: None,
            })
            .collect();
    }

    /// The servers visited through `\\server` paths, newest first.
    pub fn set_servers(&mut self, servers: &[String], cx: &mut Context<Self>) {
        self.servers = servers
            .iter()
            .map(|server| Place {
                name: format!(r"\\{server}"),
                path: Location::Local(crate::network::server_path(server)),
                icon: IconName::Network.into(),
                detail: None,
                layout: None,
                removable: false,
                color: None,
            })
            .collect();
        cx.notify();
    }

    /// The bookmarked directories, in the order they were added.
    pub fn set_favorites(&mut self, favorites: &[crate::config::Favorite], cx: &mut Context<Self>) {
        let home = crate::config::home_dir();
        self.favorites = favorites
            .iter()
            .map(|fav| {
                let path = &fav.path;
                // A renamed favorite shows the whole path as its detail, the
                // others only the parent.
                let detail = if fav.name.is_some() {
                    Some(match path.as_local() {
                        Some(local) => abbreviate(local, &home),
                        None => path.display(),
                    })
                } else {
                    path.parent().map(|p| match p.as_local() {
                        Some(local) => abbreviate(local, &home),
                        None => p.display(),
                    })
                };
                Place {
                    name: fav.display_name(),
                    path: path.clone(),
                    icon: IconName::Star.into(),
                    detail: detail.filter(|p| !p.is_empty()),
                    layout: None,
                    removable: true,
                    color: fav.color.as_deref().and_then(crate::tab_color::parse),
                }
            })
            .collect();
        cx.notify();
    }

    /// The saved layouts (whole tabs), in the order they were added.
    pub fn set_layouts(
        &mut self,
        layouts: &[crate::config::FavoriteLayout],
        cx: &mut Context<Self>,
    ) {
        self.layouts = layouts
            .iter()
            .enumerate()
            .map(|(ix, saved)| Place {
                name: saved.name.clone(),
                path: Location::Local(std::path::PathBuf::new()),
                icon: IconName::LayoutDashboard.into(),
                detail: Some(t!(
                    "{rows}x{cols} layout",
                    rows = saved.tab.layout.rows,
                    cols = saved.tab.layout.cols
                )),
                layout: Some(ix),
                removable: true,
                color: saved.tab.color.as_deref().and_then(crate::tab_color::parse),
            })
            .collect();
        cx.notify();
    }

    /// The recently visited directories, newest first.
    pub fn set_recent(&mut self, paths: &[Location], cx: &mut Context<Self>) {
        let home = crate::config::home_dir();
        self.recent = paths
            .iter()
            .map(|path| {
                let parent = path.parent().map(|p| match p.as_local() {
                    Some(local) => abbreviate(local, &home),
                    None => p.display(),
                });
                Place {
                    name: path.display_name(),
                    path: path.clone(),
                    icon: IconName::Folder.into(),
                    detail: parent.filter(|p| !p.is_empty()),
                    layout: None,
                    removable: false,
                    color: None,
                }
            })
            .collect();
        cx.notify();
    }

    /// The saved connections with their state (shown as the detail).
    pub fn set_connections(
        &mut self,
        connections: &[(
            crate::connections::ConnectionConfig,
            crate::connections::Status,
        )],
        cx: &mut Context<Self>,
    ) {
        use crate::connections::Status;
        self.connections = connections
            .iter()
            .map(|(config, status)| Place {
                name: if config.name.is_empty() {
                    config.id.clone()
                } else {
                    config.name.clone()
                },
                path: config.home(),
                icon: IconName::Globe.into(),
                detail: Some(match status {
                    Status::Disconnected => format!("{}@{}", config.user, config.host),
                    Status::Connecting => t!("connecting…").to_string(),
                    Status::Connected => t!("connected").to_string(),
                    Status::Failed(err) => t!("failed: {error}", error = err),
                }),
                layout: None,
                removable: false,
                color: None,
            })
            .collect();
        cx.notify();
    }

    /// The folded groups, for the config.
    pub fn collapsed(&self) -> &[String] {
        &self.collapsed
    }

    fn is_collapsed(&self, title: &str) -> bool {
        self.collapsed.iter().any(|t| t == title)
    }

    fn toggle_group(&mut self, title: &str, cx: &mut Context<Self>) {
        match self.collapsed.iter().position(|t| t == title) {
            Some(ix) => {
                self.collapsed.remove(ix);
            }
            None => self.collapsed.push(title.to_string()),
        }
        cx.emit(SidebarEvent::Changed);
        cx.notify();
    }

    pub fn set_current(&mut self, path: Option<Location>, cx: &mut Context<Self>) {
        if self.current != path {
            self.current = path;
            cx.notify();
        }
    }

    fn render_section(
        &self,
        title: &'static str,
        label: &'static str,
        places: &[Place],
        offset: usize,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let collapsed = self.is_collapsed(title);
        v_flex()
            .w_full()
            // The header folds the group; a chevron shows the state.
            .child(
                h_flex()
                    .id(title)
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .gap_1()
                    .text_xs()
                    .text_color(c.muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.text_color(c.accent_foreground))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(title, cx)))
                    .child(
                        Icon::new(if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size_3()
                        .flex_none(),
                    )
                    .child(label),
            )
            .when(!collapsed, |d| {
                d.children(places.iter().enumerate().map(|(i, place)| {
                    let ix = offset + i;
                    let selected =
                        place.layout.is_none() && self.current.as_ref() == Some(&place.path);
                    let path = place.path.clone();
                    let layout = place.layout;
                    // Volumes and network drives show how full they are: the
                    // used part of the row filled in, free / total at its end.
                    let free = matches!(title, "Volumes" | "Network")
                        .then(|| self.free.get(&place.path).copied())
                        .flatten();
                    let row =
                        h_flex()
                            .id(("place", ix))
                            .relative()
                            .w_full()
                            .h(rems(1.75))
                            .px_3()
                            // A colour tag: a thick stripe at the left edge.
                            .when_some(place.color, |d, color| {
                                d.border_l_4().border_color(color).pl_2()
                            })
                            .gap_2()
                            .cursor_pointer()
                            .text_sm()
                            .when(selected, |d| d.bg(c.accent).text_color(c.accent_foreground))
                            .hover(|s| s.bg(c.hover))
                            // First, so the icon and the name paint over it.
                            .when_some(free, |row, space| row.child(used_fill(space, c)))
                            .on_click(cx.listener(move |_this, _, _window, cx| {
                                cx.emit(match layout {
                                    Some(ix) => SidebarEvent::OpenLayout(ix),
                                    None => SidebarEvent::Open(path.clone()),
                                });
                            }))
                            .child(Icon::new(place.icon).size_4().flex_none().text_color(
                                if selected {
                                    c.accent_foreground
                                } else {
                                    c.muted_foreground
                                },
                            ))
                            .child(match free {
                                None => div()
                                    .flex_none()
                                    .max_w_full()
                                    .truncate()
                                    .child(place.name.clone())
                                    .into_any_element(),
                                // A mount point keeps its last part ("…/download").
                                Some(_) => div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis_start()
                                    .child(place.name.clone())
                                    .into_any_element(),
                            })
                            .when_some(free, |row, space| {
                                row.child(free_space(space, selected, c)).tooltip(
                                    move |window, cx| {
                                        Tooltip::new(t!(
                                            "{free} free of {total}",
                                            free = human_size(space.free),
                                            total = human_size(space.total)
                                        ))
                                        .build(window, cx)
                                    },
                                )
                            })
                            .when_some(place.detail.clone(), |row, detail| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(if selected {
                                            c.accent_foreground
                                        } else {
                                            c.muted_foreground
                                        })
                                        .child(detail),
                                )
                            });
                    if !place.removable {
                        // A visited server: the menu drops it from the list.
                        let server = match &place.path {
                            Location::Local(path) if title == "Network" => {
                                crate::network::server_of(path)
                                    .filter(|_| crate::network::is_server(path))
                            }
                            _ => None,
                        };
                        let Some(server) = server else {
                            return row.into_any_element();
                        };
                        let sidebar = cx.entity();
                        return row
                            .context_menu(move |menu, _, _| {
                                let (sidebar, server) = (sidebar.clone(), server.clone());
                                menu.item(PopupMenuItem::new(t!("Remove from list")).on_click(
                                    move |_, _, cx| {
                                        sidebar.update(cx, |_, cx| {
                                            cx.emit(SidebarEvent::ForgetServer(server.clone()))
                                        });
                                    },
                                ))
                            })
                            .into_any_element();
                    }
                    // Its position in its own list: drag it onto another
                    // favorite of the same kind, or use the menu, to move it.
                    let is_layout = layout.is_some();
                    let c_drop = c.drop;
                    let index = match layout {
                        Some(ix) => ix,
                        None => self
                            .favorites
                            .iter()
                            .position(|f| f.path == place.path)
                            .unwrap_or(0),
                    };
                    let count = if is_layout {
                        self.layouts.len()
                    } else {
                        self.favorites.len()
                    };
                    let name: SharedString = place.name.clone().into();
                    let row = row
                        .on_drag(
                            DragFavorite {
                                layout: is_layout,
                                index,
                            },
                            move |_drag, _offset, _window, cx| {
                                let name = name.clone();
                                cx.new(|_| FavoriteDragPreview { name })
                            },
                        )
                        // The line shows where the favorite lands: under this
                        // row when it comes from above, over it otherwise.
                        .drag_over::<DragFavorite>(move |style, drag, _, _| {
                            if drag.layout != is_layout || drag.index == index {
                                style
                            } else if drag.index < index {
                                style.border_b_2().border_color(c_drop)
                            } else {
                                style.border_t_2().border_color(c_drop)
                            }
                        })
                        .on_drop(cx.listener(move |_this, drag: &DragFavorite, _, cx| {
                            if drag.layout == is_layout && drag.index != index {
                                cx.emit(SidebarEvent::MoveFavorite {
                                    layout: is_layout,
                                    from: drag.index,
                                    to: index,
                                });
                            }
                        }));
                    // Favorites: a context menu to rename, colour, move or
                    // drop them.
                    let sidebar = cx.entity();
                    let id = match layout {
                        Some(ix) => FavoriteId::Layout(ix),
                        None => FavoriteId::Path(place.path.clone()),
                    };
                    row.context_menu(move |menu, _, _| {
                        let emit = |event: fn(FavoriteId) -> SidebarEvent| {
                            let (sidebar, id) = (sidebar.clone(), id.clone());
                            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                sidebar.update(cx, |_, cx| cx.emit(event(id.clone())));
                            }
                        };
                        let move_to = |to: usize| {
                            let sidebar = sidebar.clone();
                            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                sidebar.update(cx, |_, cx| {
                                    cx.emit(SidebarEvent::MoveFavorite {
                                        layout: is_layout,
                                        from: index,
                                        to,
                                    })
                                });
                            }
                        };
                        let mut menu = menu
                            .item(
                                PopupMenuItem::new(t!("Rename…"))
                                    .on_click(emit(SidebarEvent::RenameFavorite)),
                            )
                            .item(
                                PopupMenuItem::new(t!("Color…"))
                                    .on_click(emit(SidebarEvent::ColorFavorite)),
                            );
                        if count > 1 {
                            menu = menu.separator();
                            if index > 0 {
                                menu = menu.item(
                                    PopupMenuItem::new(t!("Move up")).on_click(move_to(index - 1)),
                                );
                            }
                            if index + 1 < count {
                                menu = menu.item(
                                    PopupMenuItem::new(t!("Move down"))
                                        .on_click(move_to(index + 1)),
                                );
                            }
                        }
                        menu.separator().item(
                            PopupMenuItem::new(t!("Remove from favorites")).on_click(emit(|id| {
                                match id {
                                    FavoriteId::Layout(ix) => SidebarEvent::RemoveLayout(ix),
                                    FavoriteId::Path(path) => SidebarEvent::RemoveFavorite(path),
                                }
                            })),
                        )
                    })
                    .into_any_element()
                }))
            })
    }
}

/// The used part of a volume's row, filled in from the left, green to red.
fn used_fill(space: platform::DiskSpace, c: &Colors) -> impl IntoElement {
    let used = space.used_fraction();
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .w(relative(used))
        .bg(fill_color(used, c.fill))
}

/// Green when empty, yellow at [`HALF_FULL`], red from [`ALMOST_FULL`],
/// shading smoothly in between.
fn fill_color(used: f32, [green, yellow, red]: [Hsla; 3]) -> Hsla {
    if used <= HALF_FULL {
        mix(green, yellow, used / HALF_FULL)
    } else {
        mix(
            yellow,
            red,
            ((used - HALF_FULL) / (ALMOST_FULL - HALF_FULL)).min(1.0),
        )
    }
}

/// `a` turned `t` (0–1) of the way to `b`, the short way round the hue.
fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let mut dh = b.h - a.h;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    Hsla {
        h: (a.h + dh * t).rem_euclid(1.0),
        s: a.s + (b.s - a.s) * t,
        l: a.l + (b.l - a.l) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// A volume's free / total space, at the end of its row.
fn free_space(space: platform::DiskSpace, selected: bool, c: &Colors) -> impl IntoElement {
    div()
        .flex_none()
        .text_xs()
        .text_color(if selected {
            c.accent_foreground
        } else {
            c.muted_foreground
        })
        .child(free_of_total(space))
}

/// Free / total, short enough for a narrow sidebar: "121/977G", "3.9/4.0T",
/// "512M/2.0T" when the units differ.
fn free_of_total(space: platform::DiskSpace) -> String {
    let (free, unit) = short_size(space.free);
    let (total, total_unit) = short_size(space.total);
    if unit == total_unit {
        format!("{free}/{total}{unit}")
    } else {
        format!("{free}{unit}/{total}{total_unit}")
    }
}

/// A size in binary units as a number and a letter: one decimal below 10.
fn short_size(bytes: u64) -> (String, &'static str) {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let (mut value, mut unit) = (bytes as f64, 0);
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let number = if value < 10.0 && unit > 0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    };
    (number, UNITS[unit])
}

/// `path` with the home directory shortened to `~`.
fn abbreviate(path: &std::path::Path, home: &std::path::Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

struct Colors {
    muted_foreground: Hsla,
    accent: Hsla,
    accent_foreground: Hsla,
    hover: Hsla,
    /// The line where a dragged favorite would land.
    drop: Hsla,
    /// The used part of a volume's row: empty, half full, almost full.
    fill: [Hsla; 3],
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let c = Colors {
            muted_foreground: theme.sidebar_foreground.alpha(0.7),
            accent: theme.sidebar_accent,
            accent_foreground: theme.sidebar_accent_foreground,
            hover: theme.list_hover,
            drop: theme.primary,
            fill: [theme.green, theme.yellow, theme.red].map(|c| c.alpha(0.22)),
        };
        let (bg, fg, border) = (
            theme.sidebar,
            theme.sidebar_foreground,
            theme.sidebar_border,
        );
        let places: Vec<Place> = self
            .places
            .iter()
            .chain(self.favorites.iter())
            .chain(self.layouts.iter())
            // Always there, last; the portal picker (no connections) returns
            // local paths only.
            .chain(trash_place().filter(|_| self.show_connections).iter())
            .cloned()
            .collect();
        let volumes = self.volumes.clone();
        let network: Vec<Place> = self
            .network_drives
            .iter()
            .chain(self.servers.iter())
            .cloned()
            .collect();
        let recent = self.recent.clone();
        let connections = self.connections.clone();

        v_flex()
            .size_full()
            .min_w_0()
            .bg(bg)
            .text_color(fg)
            .border_r_1()
            .border_color(border)
            .child(
                h_flex()
                    .h(rems(crate::app::HEADER_HEIGHT_REMS))
                    .flex_none()
                    .px_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("Places")),
                    )
                    .child(
                        Button::new("sidebar-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh();
                                this.measure_free_space(cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("sidebar-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            // Without the system places the group exists only
                            // while the user has favorites of their own.
                            .when(!places.is_empty(), |d| {
                                d.child(self.render_section(
                                    "Favorites",
                                    t!("Favorites"),
                                    &places,
                                    0,
                                    &c,
                                    cx,
                                ))
                            })
                            .when(!volumes.is_empty(), |d| {
                                d.child(self.render_section(
                                    "Volumes",
                                    t!("Volumes"),
                                    &volumes,
                                    places.len(),
                                    &c,
                                    cx,
                                ))
                            })
                            .when(!network.is_empty(), |d| {
                                d.child(self.render_section(
                                    "Network",
                                    t!("Network"),
                                    &network,
                                    places.len() + volumes.len(),
                                    &c,
                                    cx,
                                ))
                            })
                            .when(self.show_connections, |d| {
                                let offset = places.len() + volumes.len() + network.len();
                                d.child(self.render_section(
                                    "Connections",
                                    t!("Connections"),
                                    &connections,
                                    offset,
                                    &c,
                                    cx,
                                ))
                            })
                            .when(
                                self.show_connections && !self.is_collapsed("Connections"),
                                |d| {
                                    d.child(
                                        h_flex()
                                            .id("sidebar-manage-connections")
                                            .w_full()
                                            .h(rems(1.75))
                                            .px_3()
                                            .gap_2()
                                            .cursor_pointer()
                                            .text_sm()
                                            .text_color(c.muted_foreground)
                                            .hover(|s| s.bg(c.hover))
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(SidebarEvent::ManageConnections)
                                            }))
                                            .child(Icon::new(IconName::Plus).size_4().flex_none())
                                            .child(t!("Manage connections…")),
                                    )
                                },
                            )
                            .when(!recent.is_empty(), |d| {
                                let offset = places.len()
                                    + volumes.len()
                                    + network.len()
                                    + connections.len();
                                d.child(self.render_section(
                                    "Recent",
                                    t!("Recent"),
                                    &recent,
                                    offset,
                                    &c,
                                    cx,
                                ))
                            }),
                    )
                    .child(Scrollbar::vertical(&self.scroll).viewport_from_layout()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{fill_color, free_of_total, mix};
    use crate::platform::DiskSpace;
    use gpui_kit::hsla;

    #[test]
    fn the_fill_goes_green_yellow_red() {
        let (green, yellow, red) = (
            hsla(120. / 360., 0.5, 0.5, 1.),
            hsla(60. / 360., 0.5, 0.5, 1.),
            hsla(355. / 360., 0.5, 0.5, 1.),
        );
        let stops = [green, yellow, red];
        assert_eq!(fill_color(0.0, stops), green);
        assert_eq!(fill_color(0.6, stops), yellow);
        assert_eq!(fill_color(0.95, stops), red);
        let between = fill_color(0.3, stops);
        assert!((between.h - 90. / 360.).abs() < 1e-4);
        // Yellow to a red just below 360°: through orange, not round
        // through green and blue.
        let orange = mix(yellow, red, 0.5);
        assert!(orange.h < 60. / 360. && orange.h > 0.0);
    }

    #[test]
    fn free_of_total_is_short() {
        const G: u64 = 1 << 30;
        let space = |free, total| free_of_total(DiskSpace { free, total });
        assert_eq!(space(121 * G, 977 * G), "121/977G");
        assert_eq!(space(4 * G, 4096 * G), "4.0G/4.0T");
        assert_eq!(space(3994 * G, 4096 * G), "3.9/4.0T");
        assert_eq!(space(62_669 * G, 63_181 * G), "61/62T");
        assert_eq!(space(512, 1024), "512B/1.0K");
    }
}
