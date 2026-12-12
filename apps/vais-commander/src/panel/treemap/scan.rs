//! Reading a directory tree for the treemap: every file's size, summed up
//! the directories. One file system only, like `du -x`: other mounts under
//! the directory (network shares, automount points, `/proc`) are not
//! entered, so a scan of `/` neither crawls the network nor mounts anything.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
        self.children
            .sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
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

/// Shared between the scan and the UI: how far it got, and a way to stop it.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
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
    let node = pool.install(|| scan_dir(root, &name, device, progress));
    (!progress.cancelled()).then_some(node)
}

/// Enough to keep a disk or a share busy without taking every core.
const SCAN_THREADS: usize = 8;

fn scan_dir(path: &Path, name: &str, device: Option<u64>, progress: &Progress) -> Node {
    if progress.cancelled() {
        return Node::dir(name, Vec::new());
    }
    let Ok(read) = fs::read_dir(path) else {
        return Node::dir(name, Vec::new());
    };
    let mut children = Vec::new();
    let mut dirs = Vec::new();
    for entry in read.flatten() {
        // Not followed: a link counts as itself, never as what it points to.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if meta.is_dir() {
            if device.is_none() || device_of(&meta) == device {
                dirs.push((entry.path(), entry_name));
            }
            continue;
        }
        progress.files.fetch_add(1, Ordering::Relaxed);
        progress.bytes.fetch_add(meta.len(), Ordering::Relaxed);
        children.push(Node::file(&entry_name, meta.len()));
    }
    children.par_extend(
        dirs.into_par_iter()
            .map(|(path, name)| scan_dir(&path, &name, device, progress)),
    );
    Node::dir(name, children)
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

/// The extensions that take the most space in the tree, largest first.
pub fn top_extensions(root: &Node, count: usize) -> Vec<String> {
    fn walk(node: &Node, sizes: &mut HashMap<String, u64>) {
        for child in &node.children {
            if child.is_dir {
                walk(child, sizes);
            } else if let Some(ext) = extension(&child.name) {
                *sizes.entry(ext).or_default() += child.size;
            }
        }
    }
    let mut sizes = HashMap::new();
    walk(root, &mut sizes);
    let mut sizes: Vec<(String, u64)> = sizes.into_iter().filter(|(_, s)| *s > 0).collect();
    sizes.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.into_iter().take(count).map(|(ext, _)| ext).collect()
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
        assert_eq!(top_extensions(&root, 5), vec!["bin", "txt"]);
        fs::remove_dir_all(&dir).unwrap();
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
