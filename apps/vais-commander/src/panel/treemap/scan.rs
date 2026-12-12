//! Reading a directory tree for the treemap: every file's size, summed up
//! the directories. One file system only, like `du -x`: other mounts under
//! the directory (network shares, automount points, `/proc`) are not
//! entered, so a scan of `/` neither crawls the network nor mounts anything.
//!
//! While it runs, the tree grows in a shared form ([`Dir`]) that
//! [`Progress::snapshot`] copies, leaving out what is too small to see, so
//! the map can be drawn as the scan goes.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rayon::prelude::*;

/// A file or directory of the scanned tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: Box<str>,
    /// Bytes: the file's length, the sum of a directory's files.
    pub size: u64,
    /// Files: 1 for a file, those inside for a directory.
    pub files: u64,
    pub is_dir: bool,
    /// Largest first.
    pub children: Vec<Node>,
}

impl Node {
    pub fn file(name: &str, size: u64) -> Self {
        Node {
            name: name.into(),
            size,
            files: 1,
            is_dir: false,
            children: Vec::new(),
        }
    }

    pub fn dir(name: &str, children: Vec<Node>) -> Self {
        let mut node = Node {
            name: name.into(),
            size: 0,
            files: 0,
            is_dir: true,
            children,
        };
        node.total();
        node
    }

    /// Sum the children up and sort them, largest first.
    fn total(&mut self) {
        sort(&mut self.children);
        self.size = self.children.iter().map(|c| c.size).sum();
        self.files = self.children.iter().map(|c| c.files).sum();
    }

    /// The node at `rel`, a path relative to this one.
    pub fn descend(&self, rel: &Path) -> Option<&Node> {
        let mut node = self;
        for part in rel.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            let name = name.to_str()?;
            node = node.children.iter().find(|c| &*c.name == name)?;
        }
        Some(node)
    }

    /// Bring the directory at `rel` in line with a fresh listing of it
    /// (`name`, is a directory, size): what is gone goes, files take their
    /// new size and new files come in. A new directory waits for a rescan.
    /// The sizes above it are summed up again. Whether anything changed;
    /// `None` when `rel` is not in the tree.
    pub fn sync(&mut self, rel: &Path, listing: &[(String, bool, u64)]) -> Option<bool> {
        let parts: Vec<&str> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        self.sync_at(&parts, listing)
    }

    fn sync_at(&mut self, parts: &[&str], listing: &[(String, bool, u64)]) -> Option<bool> {
        let Some((first, rest)) = parts.split_first() else {
            let before: Vec<(Box<str>, u64)> = self
                .children
                .iter()
                .map(|c| (c.name.clone(), c.size))
                .collect();
            let listed: HashMap<&str, (bool, u64)> = listing
                .iter()
                .map(|(name, is_dir, size)| (name.as_str(), (*is_dir, *size)))
                .collect();
            self.children.retain(|c| {
                listed
                    .get(&*c.name)
                    .is_some_and(|(dir, _)| *dir == c.is_dir)
            });
            for (name, (is_dir, size)) in &listed {
                if *is_dir {
                    continue;
                }
                match self.children.iter_mut().find(|c| &*c.name == *name) {
                    Some(child) => child.size = *size,
                    None => self.children.push(Node::file(name, *size)),
                }
            }
            self.total();
            let after = self.children.iter().map(|c| (c.name.clone(), c.size));
            return Some(!before.into_iter().eq(after));
        };
        let child = self
            .children
            .iter_mut()
            .find(|c| c.is_dir && &*c.name == *first)?;
        let changed = child.sync_at(rest, listing)?;
        if changed {
            self.total();
        }
        Some(changed)
    }
}

/// Largest first, by name among equals.
fn sort(nodes: &mut [Node]) {
    nodes.sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
}

/// A copy of `node` without what is smaller than `min` (its size still
/// counts what is left out).
fn pruned(node: &Node, min: u64) -> Node {
    Node {
        name: node.name.clone(),
        size: node.size,
        files: node.files,
        is_dir: node.is_dir,
        children: node
            .children
            .iter()
            .take_while(|c| c.size >= min)
            .map(|c| pruned(c, min))
            .collect(),
    }
}

/// A directory while the scan is in it: sums of what was found so far, the
/// files and finished subdirectories, and the subdirectories still read.
struct Dir {
    name: Box<str>,
    size: AtomicU64,
    files: AtomicU64,
    state: Mutex<DirState>,
}

#[derive(Default)]
struct DirState {
    done: Vec<Node>,
    running: Vec<Arc<Dir>>,
}

impl Dir {
    fn new(name: &str) -> Arc<Self> {
        Arc::new(Dir {
            name: name.into(),
            size: AtomicU64::new(0),
            files: AtomicU64::new(0),
            state: Mutex::default(),
        })
    }

    /// The finished directory, its children moved out.
    fn take_node(&self) -> Node {
        let done = std::mem::take(&mut self.state.lock().unwrap().done);
        Node::dir(&self.name, done)
    }

    /// What was found so far, without what is smaller than `min`.
    fn snapshot(&self, min: u64) -> Node {
        let (mut children, running) = {
            let state = self.state.lock().unwrap();
            let done: Vec<Node> = state
                .done
                .iter()
                .filter(|c| c.size >= min)
                .map(|c| pruned(c, min))
                .collect();
            (done, state.running.clone())
        };
        children.extend(
            running
                .iter()
                .filter(|d| d.size.load(Ordering::Relaxed) >= min)
                .map(|d| d.snapshot(min)),
        );
        sort(&mut children);
        // Read after the children, so the sums are not behind theirs.
        let size = self.size.load(Ordering::Relaxed);
        let files = self.files.load(Ordering::Relaxed);
        Node {
            name: self.name.clone(),
            size: size.max(children.iter().map(|c| c.size).sum()),
            files: files.max(children.iter().map(|c| c.files).sum()),
            is_dir: true,
            children,
        }
    }
}

/// Shared between the scan and the UI: how far it got, the tree so far, and
/// a way to stop it.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    cancel: AtomicBool,
    root: OnceLock<Arc<Dir>>,
    /// Bytes by extension.
    extensions: Mutex<HashMap<String, u64>>,
}

/// A snapshot leaves out what takes less than this share of the whole: far
/// below the smallest tile the map draws.
const SNAPSHOT_DETAIL: u64 = 500_000;

impl Progress {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The tree found so far, without what is too small to draw; none
    /// before the scan has started.
    pub fn snapshot(&self) -> Option<Node> {
        let root = self.root.get()?;
        let min = (root.size.load(Ordering::Relaxed) / SNAPSHOT_DETAIL).max(1);
        Some(root.snapshot(min))
    }

    /// The extensions that take the most space so far, largest first.
    pub fn top_extensions(&self, count: usize) -> Vec<String> {
        let sizes = self.extensions.lock().unwrap();
        let mut sizes: Vec<(&String, &u64)> = sizes.iter().filter(|(_, s)| **s > 0).collect();
        sizes.sort_unstable_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        sizes
            .into_iter()
            .take(count)
            .map(|(ext, _)| ext.clone())
            .collect()
    }
}

/// Scan `root`; `None` when cancelled or not a readable directory. Runs on
/// the calling thread and a few of its own.
pub fn scan(root: &Path, progress: &Progress) -> Option<Node> {
    let meta = fs::metadata(root).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let device = device_of(&meta);
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(SCAN_THREADS)
        .thread_name(|i| format!("treemap-scan-{i}"))
        .build()
        .ok()?;
    let dir = progress.root.get_or_init(|| Dir::new(&name)).clone();
    pool.install(|| scan_dir(root, &dir, &[], device, progress));
    (!progress.cancelled()).then(|| dir.take_node())
}

/// Enough to keep a disk or a share busy without taking every core.
const SCAN_THREADS: usize = 8;

/// Read `path` into `dir` and its subdirectories in parallel, then hand
/// the finished node to the directory above (the last of `ancestors`).
fn scan_dir(
    path: &Path,
    dir: &Arc<Dir>,
    ancestors: &[&Dir],
    device: Option<u64>,
    progress: &Progress,
) {
    if !progress.cancelled()
        && let Ok(read) = fs::read_dir(path)
    {
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let (mut bytes, mut extensions) = (0, HashMap::<String, u64>::new());
        for entry in read.flatten() {
            // Not followed: a link counts as itself, never as what it points to.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_dir() {
                if device.is_none() || device_of(&meta) == device {
                    dirs.push((entry.path(), Dir::new(&entry_name)));
                }
                continue;
            }
            bytes += meta.len();
            if let Some(ext) = extension(&entry_name) {
                *extensions.entry(ext).or_default() += meta.len();
            }
            files.push(Node::file(&entry_name, meta.len()));
        }
        let count = files.len() as u64;
        progress.files.fetch_add(count, Ordering::Relaxed);
        progress.bytes.fetch_add(bytes, Ordering::Relaxed);
        if !extensions.is_empty() {
            let mut all = progress.extensions.lock().unwrap();
            for (ext, size) in extensions {
                *all.entry(ext).or_default() += size;
            }
        }
        for d in std::iter::once(&**dir).chain(ancestors.iter().copied()) {
            d.size.fetch_add(bytes, Ordering::Relaxed);
            d.files.fetch_add(count, Ordering::Relaxed);
        }
        {
            let mut state = dir.state.lock().unwrap();
            state.done.extend(files);
            state.running.extend(dirs.iter().map(|(_, d)| d.clone()));
        }
        let mut chain = ancestors.to_vec();
        chain.push(dir);
        dirs.into_par_iter()
            .for_each(|(path, child)| scan_dir(&path, &child, &chain, device, progress));
    }
    if let Some(parent) = ancestors.last() {
        let mut state = parent.state.lock().unwrap();
        let node = dir.take_node();
        state.running.retain(|d| !Arc::ptr_eq(d, dir));
        state.done.push(node);
    }
}

#[cfg(unix)]
fn device_of(meta: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.dev())
}

/// Windows: mounted folders and junctions are reparse points, which
/// `DirEntry::metadata` reports as links and the scan does not enter.
#[cfg(not(unix))]
fn device_of(_meta: &fs::Metadata) -> Option<u64> {
    None
}

/// The extension a file is coloured by: lowercase, none for dotfiles.
pub fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_sums_up_largest_first() {
        let dir = std::env::temp_dir().join(format!("vais-treemap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("big/inner")).unwrap();
        fs::write(dir.join("small.txt"), vec![0u8; 10]).unwrap();
        fs::write(dir.join("big/a.bin"), vec![0u8; 1000]).unwrap();
        fs::write(dir.join("big/inner/b.bin"), vec![0u8; 500]).unwrap();
        let progress = Progress::default();
        let root = scan(&dir, &progress).unwrap();
        assert_eq!(root.size, 1510);
        assert_eq!(root.files, 3);
        assert_eq!(progress.files.load(Ordering::Relaxed), 3);
        assert_eq!(&*root.children[0].name, "big");
        assert_eq!(root.children[0].size, 1500);
        let inner = root.descend(Path::new("big/inner")).unwrap();
        assert_eq!(inner.size, 500);
        assert_eq!(progress.top_extensions(5), vec!["bin", "txt"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_snapshot_shows_the_tree_so_far() {
        // root: a finished "photos", a "videos" still being read, a file.
        let root = Dir::new("root");
        let videos = Dir::new("videos");
        let photos = Node::dir(
            "photos",
            vec![Node::file("a.jpg", 300), Node::file("tiny.jpg", 1)],
        );
        videos
            .state
            .lock()
            .unwrap()
            .done
            .push(Node::file("a.mkv", 1000));
        for (dir, size, files) in [(&videos, 1000, 1), (&root, 1351, 4)] {
            dir.size.store(size, Ordering::Relaxed);
            dir.files.store(files, Ordering::Relaxed);
        }
        {
            let mut state = root.state.lock().unwrap();
            state.done.extend([photos, Node::file("notes.txt", 50)]);
            state.running.push(videos.clone());
        }
        let snapshot = root.snapshot(10);
        assert_eq!((snapshot.size, snapshot.files), (1351, 4));
        let names: Vec<&str> = snapshot.children.iter().map(|c| &*c.name).collect();
        assert_eq!(names, ["videos", "photos", "notes.txt"]);
        // Too small to draw: left out, but still in the sizes.
        let photos = snapshot.descend(Path::new("photos")).unwrap();
        assert_eq!((photos.size, photos.children.len()), (301, 1));
        assert_eq!(snapshot.children[0].children.len(), 1);
    }

    #[test]
    fn a_listing_updates_the_tree() {
        let mut root = Node::dir(
            "root",
            vec![
                Node::dir(
                    "photos",
                    vec![Node::file("a.jpg", 300), Node::file("b.jpg", 200)],
                ),
                Node::file("notes.txt", 50),
            ],
        );
        // b.jpg deleted, a.jpg grew, c.jpg is new.
        let listing = vec![
            ("a.jpg".to_string(), false, 400),
            ("c.jpg".to_string(), false, 10),
        ];
        assert_eq!(root.sync(Path::new("photos"), &listing), Some(true));
        assert_eq!(root.sync(Path::new("photos"), &listing), Some(false));
        let photos = root.descend(Path::new("photos")).unwrap();
        assert_eq!(photos.size, 410);
        assert_eq!(&*photos.children[0].name, "a.jpg");
        assert_eq!(root.size, 460);
        assert_eq!(root.files, 3);
        assert_eq!(root.sync(Path::new("missing"), &listing), None);
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("Movie.MKV").as_deref(), Some("mkv"));
        assert_eq!(extension(".bashrc"), None);
        assert_eq!(extension("README"), None);
        assert_eq!(extension("archive.tar.gz").as_deref(), Some("gz"));
    }
}
