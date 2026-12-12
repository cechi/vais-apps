//! The few places where the file system differs between operating systems.
//!
//! Linux is the only tested platform so far; the macOS and Windows branches
//! follow the platform conventions but are untested.

use std::path::{Path, PathBuf};

/// Whether an entry is hidden by the platform's convention.
#[cfg(not(windows))]
pub fn is_hidden(name: &str, _meta: Option<&std::fs::Metadata>) -> bool {
    name.starts_with('.')
}

#[cfg(windows)]
pub fn is_hidden(name: &str, meta: Option<&std::fs::Metadata>) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    name.starts_with('.') || meta.is_some_and(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
}

/// Top-level roots: `/` on Unix, the mounted drive letters on Windows.
#[cfg(not(windows))]
pub fn roots() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

#[cfg(windows)]
pub fn roots() -> Vec<PathBuf> {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    // The drive mask, not a look at each drive: a mapped network drive whose
    // server is gone would hold the caller up for many seconds.
    // SAFETY: no arguments, no pointers.
    let mask = unsafe { GetLogicalDrives() };
    let drives: Vec<PathBuf> = (0..26u8)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| PathBuf::from(format!("{}:\\", (b'A' + bit) as char)))
        .collect();
    if drives.is_empty() {
        vec![PathBuf::from("C:\\")]
    } else {
        drives
    }
}

/// Where to go when nothing better is known (empty path input, no home dir).
pub fn default_root() -> PathBuf {
    roots()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// The synthetic "list of roots" location, used above drive roots on Windows.
/// An empty path is the sentinel; it never names a real directory.
pub fn roots_path() -> PathBuf {
    PathBuf::new()
}

pub fn is_roots_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

/// Whether a `..` entry above `path` makes sense: a parent directory, or the
/// roots listing when there is more than one root.
pub fn parent_of(path: &Path) -> Option<PathBuf> {
    if is_roots_path(path) {
        return None;
    }
    // A share's root is below its server, the server below the roots.
    if cfg!(windows)
        && let Some(parent) = crate::network::parent(path)
    {
        return Some(parent);
    }
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Some(parent.to_path_buf()),
        _ if roots().len() > 1 => Some(roots_path()),
        _ => None,
    }
}

/// Home and the standard user folders that exist, with an icon for each.
pub fn user_places() -> Vec<(String, PathBuf, gpui_kit::component::IconName)> {
    use gpui_kit::component::IconName;
    let mut places = Vec::new();
    let Some(dirs) = directories::UserDirs::new() else {
        return places;
    };
    places.push((
        t!("Home").to_string(),
        dirs.home_dir().to_path_buf(),
        IconName::User,
    ));
    let home = dirs.home_dir();
    // XDG user dirs when configured, else the conventional folder names
    // (English on disk, translated in the sidebar).
    let known: [(&str, &str, Option<&Path>, IconName); 6] = [
        (
            "Desktop",
            t!("Desktop"),
            dirs.desktop_dir(),
            IconName::Frame,
        ),
        (
            "Documents",
            t!("Documents"),
            dirs.document_dir(),
            IconName::FileText,
        ),
        (
            "Downloads",
            t!("Downloads"),
            dirs.download_dir(),
            IconName::Inbox,
        ),
        (
            "Pictures",
            t!("Pictures"),
            dirs.picture_dir(),
            IconName::GalleryVerticalEnd,
        ),
        ("Music", t!("Music"), dirs.audio_dir(), IconName::Mic),
        ("Videos", t!("Videos"), dirs.video_dir(), IconName::Play),
    ];
    for (folder, label, dir, icon) in known {
        let dir = dir
            .map(Path::to_path_buf)
            .filter(|d| d.is_dir())
            .or_else(|| Some(home.join(folder)).filter(|d| d.is_dir()));
        if let Some(dir) = dir {
            places.push((label.to_string(), dir, icon));
        }
    }
    places
}

/// Mounted volumes worth listing: the roots plus real file systems mounted
/// under the usual media/mount locations. Network drives on Windows are in
/// [`network_drives`] instead.
pub fn volumes() -> Vec<(String, PathBuf)> {
    // Only Linux and macOS add to the list below.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(unused_mut))]
    let mut volumes: Vec<(String, PathBuf)> = roots()
        .into_iter()
        .filter(|r| !is_network_drive(r))
        .map(|r| (r.to_string_lossy().into_owned(), r))
        .collect();
    #[cfg(target_os = "linux")]
    {
        const REAL_FS: [&str; 22] = [
            "ext2",
            "ext3",
            "ext4",
            "btrfs",
            "xfs",
            "zfs",
            "f2fs",
            "vfat",
            "exfat",
            "ntfs",
            "ntfs3",
            "fuseblk",
            "nfs",
            "nfs4",
            "cifs",
            "smb3",
            "autofs",
            "fuse.sshfs",
            "iso9660",
            "udf",
            "hfsplus",
            "apfs",
        ];
        if let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") {
            for line in mounts.lines() {
                let mut fields = line.split_whitespace();
                let (Some(_dev), Some(target), Some(fstype)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                if !REAL_FS.contains(&fstype) || target == "/" {
                    continue;
                }
                // Keep user-facing mount points, skip system subvolumes and internals.
                let user_facing = target.starts_with("/mnt/")
                    || target.starts_with("/media/")
                    || target.starts_with("/run/media/")
                    || target == "/home"
                    || target.starts_with("/home/")
                    || target.starts_with("/Volumes/");
                if !user_facing || target.contains("/docker/") {
                    continue;
                }
                let target = target.replace("\\040", " ");
                let path = PathBuf::from(&target);
                if volumes.iter().any(|(_, p)| *p == path) {
                    continue;
                }
                // The full mount point: names like "home" repeat across mounts.
                volumes.push((target.clone(), path));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(rd) = std::fs::read_dir("/Volumes") {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() && !volumes.iter().any(|(_, p)| *p == path) {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    volumes.push((name, path));
                }
            }
        }
    }
    volumes
}

#[cfg(not(windows))]
fn is_network_drive(_root: &Path) -> bool {
    false
}

#[cfg(windows)]
fn is_network_drive(root: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;
    const DRIVE_REMOTE: u32 = 4;
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated wide string.
    unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) == DRIVE_REMOTE }
}

/// Drive letters mapped to network shares, each with the share it shows
/// (`\\nas\data`) when Windows knows it.
#[cfg(not(windows))]
pub fn network_drives() -> Vec<(PathBuf, Option<String>)> {
    Vec::new()
}

#[cfg(windows)]
pub fn network_drives() -> Vec<(PathBuf, Option<String>)> {
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::core::{PCWSTR, PWSTR};
    roots()
        .into_iter()
        .filter(|root| is_network_drive(root))
        .map(|root| {
            // `Z:` without the backslash names the connection.
            let local: Vec<u16> = root
                .to_string_lossy()
                .trim_end_matches('\\')
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let mut remote = [0u16; 1024];
            let mut len = remote.len() as u32;
            // SAFETY: a NUL-terminated name and a buffer of `len` characters.
            let status = unsafe {
                WNetGetConnectionW(PCWSTR(local.as_ptr()), PWSTR(remote.as_mut_ptr()), &mut len)
            };
            let share = status.is_ok().then(|| {
                let end = remote.iter().position(|&c| c == 0).unwrap_or(remote.len());
                String::from_utf16_lossy(&remote[..end])
            });
            (root, share)
        })
        .collect()
}

/// Open the user's terminal emulator in `dir`.
pub fn open_terminal(dir: &Path) -> std::io::Result<()> {
    use std::process::Command;
    #[cfg(target_os = "macos")]
    {
        return Command::new("open")
            .args(["-a", "Terminal"])
            .arg(dir)
            .spawn()
            .map(|_| ());
    }
    #[cfg(windows)]
    {
        return Command::new("cmd")
            .args(["/C", "start", "cmd"])
            .current_dir(dir)
            .spawn()
            .map(|_| ());
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(term) = std::env::var("TERMINAL") {
            if !term.is_empty() {
                candidates.push(term);
            }
        }
        for name in [
            "xdg-terminal-exec",
            "ghostty",
            "alacritty",
            "kitty",
            "foot",
            "wezterm",
            "gnome-terminal",
            "konsole",
            "xterm",
        ] {
            candidates.push(name.to_string());
        }
        let mut last_err = std::io::Error::other(t!("no terminal emulator found"));
        for term in candidates {
            match Command::new(&term).current_dir(dir).spawn() {
                Ok(_) => return Ok(()),
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }
}

/// Human readable label for a location, for the path bar and tab titles.
/// Free bytes on the file system holding `path`, for the panel footer.
pub fn free_space(path: &Path) -> Option<u64> {
    disk_space(path).map(|space| space.free)
}

/// The size of a file system and what of it is free for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    pub free: u64,
    pub total: u64,
}

impl DiskSpace {
    /// The part in use, 0 to 1.
    pub fn used_fraction(self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (1.0 - self.free as f64 / self.total as f64).clamp(0.0, 1.0) as f32
    }
}

#[cfg(unix)]
pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a zeroed struct the call fills in.
    let ok = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0;
    ok.then(|| DiskSpace {
        free: stat.f_bavail as u64 * stat.f_frsize as u64,
        total: stat.f_blocks as u64 * stat.f_frsize as u64,
    })
}

#[cfg(windows)]
pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: a NUL-terminated wide string and valid out-pointers.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free),
            Some(&mut total),
            None,
        )
    }
    .ok()
    .map(|_| DiskSpace { free, total })
}

/// Whether something is mounted at a volume's mount point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeState {
    /// An automount point (autofs) with nothing mounted on it: asking for
    /// its free space would mount it.
    Unmounted,
    Mounted,
    /// Mounted by an automounter, which unmounts it once it sits idle; every
    /// look at it (even its free space) counts as use and keeps it mounted.
    Automounted,
}

pub fn volume_state(mount: &Path) -> VolumeState {
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") {
        return state_in(&mounts, mount);
    }
    let _ = mount;
    VolumeState::Mounted
}

/// What `/proc/self/mounts` says about `mount`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn state_in(mounts: &str, mount: &Path) -> VolumeState {
    let target = mount.to_string_lossy().replace(' ', "\\040");
    let (mut automount, mut mounted) = (false, false);
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_dev), Some(at), Some(fstype)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if at == target {
            if fstype == "autofs" {
                automount = true;
            } else {
                mounted = true;
            }
        }
    }
    match (automount, mounted) {
        (true, true) => VolumeState::Automounted,
        (true, false) => VolumeState::Unmounted,
        // Mounted, or no mount point of its own (`/home` on the root file system).
        (false, _) => VolumeState::Mounted,
    }
}

pub fn display_name(path: &Path) -> String {
    if is_roots_path(path) {
        return t!("Computer").to_string();
    }
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_are_never_empty() {
        assert!(!roots().is_empty());
        assert!(roots().iter().all(|r| r.is_absolute()));
    }

    #[test]
    fn automount_points_count_only_when_mounted() {
        let mounts = "\
/dev/sda1 / ext4 rw 0 0
systemd-1 /mnt/media autofs rw 0 0
//nas/media /mnt/media cifs rw 0 0
systemd-1 /mnt/backup autofs rw 0 0
/dev/sdb1 /mnt/my\\040disk ext4 rw 0 0
";
        let state = |path: &str| state_in(mounts, Path::new(path));
        assert_eq!(state("/mnt/media"), VolumeState::Automounted);
        assert_eq!(state("/mnt/backup"), VolumeState::Unmounted);
        assert_eq!(state("/mnt/my disk"), VolumeState::Mounted);
        // On the root file system, not a mount of its own.
        assert_eq!(state("/home"), VolumeState::Mounted);
    }

    #[test]
    fn parent_chain_ends() {
        let mut p = default_root().join("a").join("b");
        let mut steps = 0;
        while let Some(parent) = parent_of(&p) {
            p = parent;
            steps += 1;
            assert!(steps < 10, "parent chain does not terminate");
        }
        assert!(steps >= 2);
    }

    #[test]
    fn roots_sentinel() {
        assert!(is_roots_path(&roots_path()));
        assert_eq!(display_name(&roots_path()), "Computer");
        assert_eq!(display_name(Path::new("/usr/lib")), "lib");
    }
}
