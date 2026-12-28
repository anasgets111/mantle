//! [`FoldersController`] owns `mantle.folders`, with one listing task per watched folder (ADR-0120).

pub use shared::state::folders::{FileEntry, Folder, FoldersState};

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use shared::warn;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::UnboundedSender;

use crate::capabilities::{epoch_seconds, replace, update};
use crate::task::AbortOnDrop;

/// Relist 200ms after the last event. Forty wallpapers produce forty `CREATE`/`CLOSE_WRITE` pairs;
/// one listing after the burst is the point.
const RELIST_DEBOUNCE: Duration = Duration::from_millis(200);

/// A folder's listing task, ended when this drops, and filter. Repeating the same filter is a no-op.
struct Watch {
    _task: AbortOnDrop,
    extensions: Vec<String>,
}

pub struct FoldersController {
    state: Arc<Mutex<FoldersState>>,
    watches: Mutex<HashMap<String, Watch>>,
    events: UnboundedSender<()>,
    proc_root: PathBuf,
}

impl FoldersController {
    /// Builds with nothing watched. A config names folders on demand, so there is no startup scan.
    pub fn new(proc_root: PathBuf, events: UnboundedSender<()>) -> Self {
        FoldersController {
            state: Arc::new(Mutex::new(FoldersState::default())),
            watches: Mutex::new(HashMap::new()),
            events,
            proc_root,
        }
    }

    pub fn snapshot(&self) -> FoldersState {
        self.state.lock().expect("folders state mutex poisoned").clone()
    }

    /// Starts following `path`, or re-pushes the current listing for the same `extensions`. A
    /// generation swap calls `watch` again and reads this snapshot; a different filter replaces
    /// the watch because its listing used the old filter.
    pub fn watch(&self, path: &str, extensions: Vec<String>) {
        let key = folder_key(path);
        {
            let mut watches = self.watches.lock().expect("folders watches mutex poisoned");
            if watches.get(&key).is_some_and(|existing| existing.extensions == extensions) {
                let _ = self.events.send(());
                return;
            }
            // Ended before the listing is reset, or its last result could land in the new one.
            watches.remove(&key);
            self.state.lock().expect("folders state mutex poisoned").watched.insert(key.clone(), Folder::default());
            let task = AbortOnDrop(crate::task::spawn(follow_folder(
                PathBuf::from(&key),
                mount_changes(&self.proc_root),
                key.clone(),
                extensions.clone(),
                Arc::clone(&self.state),
                self.events.clone(),
            )));
            watches.insert(key, Watch { _task: task, extensions });
        }
        let _ = self.events.send(());
    }

    /// Drops every watch, for a generation that is gone: nothing else does, and its replacement
    /// hydrates from this payload before it asks for the folders it wants.
    pub fn forget_watches(&self) {
        let watches = std::mem::take(&mut *self.watches.lock().expect("folders watches mutex poisoned"));
        if watches.is_empty() {
            return;
        }
        drop(watches);
        self.state.lock().expect("folders state mutex poisoned").watched.clear();
        let _ = self.events.send(());
    }

    /// Stops following `path` and removes it from the payload; an unwatched path is a no-op.
    pub fn unwatch(&self, path: &str) {
        let key = folder_key(path);
        let removed = self.watches.lock().expect("folders watches mutex poisoned").remove(&key);
        if removed.is_none() {
            return;
        }
        drop(removed);
        self.state.lock().expect("folders state mutex poisoned").watched.remove(&key);
        let _ = self.events.send(());
    }
}

pub use shared::folder_key;

/// An empty filter matches every file; otherwise the case-folded extension must be listed. A
/// file without an extension never matches a non-empty filter.
pub fn matches_extension(name: &str, extensions: &[String]) -> bool {
    if extensions.is_empty() {
        return true;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    extensions.contains(&ext)
}

/// Lists `dir` for [`Folder::entries`]. Blocking: `read_dir` plus one `stat` per entry, so callers
/// use `spawn_blocking`.
pub fn list_folder(dir: &Path, extensions: &[String]) -> std::io::Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || !matches_extension(name, extensions) {
            continue;
        }
        // `metadata`, not `file_type`, includes symlinks to files.
        let Ok(metadata) = entry.path().metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().map_or(0, epoch_seconds);
        entries.push(FileEntry {
            name: name.to_string(),
            path: entry.path().to_string_lossy().into_owned(),
            modified,
            size: metadata.len(),
        });
    }
    entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.name.clone()));
    Ok(entries)
}

async fn relist(
    dir: &Path,
    key: &str,
    extensions: &[String],
    state: &Mutex<FoldersState>,
    events: &UnboundedSender<()>,
) {
    let dir = dir.to_path_buf();
    let extensions = extensions.to_vec();
    let listed = tokio::task::spawn_blocking(move || list_folder(&dir, &extensions)).await;
    let folder = match listed {
        Ok(Ok(entries)) => Folder { ready: true, entries, error: None },
        Ok(Err(err)) => Folder { ready: true, entries: Vec::new(), error: Some(err.to_string()) },
        Err(err) => Folder { ready: true, entries: Vec::new(), error: Some(format!("listing task failed: {err}")) },
    };
    // Absent when the folder was unwatched while listing ran.
    update(state, events, |state| state.watched.get_mut(key).is_some_and(|current| replace(current, folder)));
}

/// Listing events: entries appearing, finishing writes, or going away. Exclude `MODIFY`, which a
/// copy emits per chunk; `CLOSE_WRITE` marks its end. `DELETE_SELF`/`MOVE_SELF` catch folder loss.
pub(crate) fn watch_mask() -> WatchMask {
    crate::watcher::watch_mask() | WatchMask::DELETE_SELF
}

/// What an ancestor of a missing folder reports: the awaited child arriving, or the ancestor going.
fn ancestor_mask() -> WatchMask {
    WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::DELETE_SELF | WatchMask::MOVE_SELF
}

/// What a symlink's directory reports when the link is made, replaced or removed.
fn link_mask() -> WatchMask {
    WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::DELETE | WatchMask::MOVED_FROM | WatchMask::MASK_ADD
}

/// `path`'s device and inode, which a mount over it changes.
fn identity(path: &Path) -> std::io::Result<(u64, u64)> {
    path.metadata().map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Whether a failed call says the path is not there, rather than that it cannot be read now.
fn is_missing(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Where a folder's own watch sits: on the folder, or while it is missing on its nearest existing
/// ancestor.
struct Nearest {
    at: PathBuf,
    /// [`identity`] of `at` from just before the watch.
    identity: Option<(u64, u64)>,
    watch: WatchDescriptor,
    /// The name under `at` that leads to the missing folder.
    child: Option<OsString>,
}

/// Watches `dir`, or its nearest existing ancestor. Past a link that names nothing yet, that is
/// its target's.
fn watch_nearest(inotify: &Inotify, dir: &Path) -> std::io::Result<Nearest> {
    let mut child = None;
    let mut at = dir.to_path_buf();
    loop {
        let mask = if child.is_none() { watch_mask() } else { ancestor_mask() };
        let identity = identity(&at).ok();
        // Added to the mask `watch_links` may have put on the same directory.
        match inotify.watches().add(&at, mask | WatchMask::MASK_ADD) {
            Ok(watch) => return Ok(Nearest { at, identity, watch, child }),
            Err(err) if is_missing(&err) => {
                let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else { return Err(err) };
                at = match at.read_link() {
                    Ok(target) => parent.join(target),
                    Err(_) => {
                        child = Some(name.to_owned());
                        parent.to_path_buf()
                    }
                };
            }
            Err(err) => return Err(err),
        }
    }
}

/// Watches the directory of each symlink `path` goes through, links of links included, and records
/// the link's name: a watch follows links, so a retargeted one leaves it on the old folder. A
/// directory this user cannot read is skipped, which leaves its link unfollowed.
fn watch_links(inotify: &Inotify, path: &Path, links: &mut Vec<(WatchDescriptor, OsString)>) {
    for at in path.ancestors().filter(|at| at.is_symlink()) {
        let (Some(parent), Some(name)) = (at.parent(), at.file_name()) else { continue };
        let Ok(watch) = inotify.watches().add(parent, link_mask()) else { continue };
        let link = (watch, name.to_owned());
        if links.contains(&link) {
            continue;
        }
        links.push(link);
        // Read after the watch, so a link replaced in between is seen one way or the other.
        if let Ok(target) = at.read_link() {
            watch_links(inotify, &parent.join(target), links);
        }
    }
}

/// `mountinfo`, which polls as priority once a mount changes. inotify says nothing of a mount, which
/// covers the watched directory. `None` leaves mounts unseen.
fn mount_changes(proc_root: &Path) -> Option<AsyncFd<File>> {
    let mountinfo = File::open(proc_root.join("self/mountinfo")).ok()?;
    // SAFETY: the AsyncFd owns the file, so its fd stays open and unchanged until the AsyncFd drops.
    unsafe { AsyncFd::register_with_interest(mountinfo, Interest::PRIORITY) }.ok()
}

async fn mounts_changed(mounts: Option<&AsyncFd<File>>) {
    if let Some(mounts) = mounts
        && let Ok(mut changed) = mounts.ready(Interest::PRIORITY).await
    {
        return changed.clear_ready();
    }
    std::future::pending().await
}

/// Lists a folder, then relists after each settled inotify burst until abort. A missing folder
/// waits on its nearest existing ancestor for the path to appear, and a lost one is listed once
/// more (recording the error) and waits the same way. A retargeted link or a mount that changes what
/// the path names starts over too. A folder that cannot be watched is tried again on each mount:
/// udisks makes a mount point only root can read, then mounts over it.
async fn follow_folder(
    dir: PathBuf,
    mounts: Option<AsyncFd<File>>,
    key: String,
    extensions: Vec<String>,
    state: Arc<Mutex<FoldersState>>,
    events: UnboundedSender<()>,
) {
    let mut warned = None;
    loop {
        // Watching comes before listing, so a file created in between is in one or the other.
        let watching = Inotify::init().and_then(|inotify| {
            let mut links = Vec::new();
            watch_links(&inotify, &dir, &mut links);
            let nearest = watch_nearest(&inotify, &dir)?;
            Ok((inotify.into_event_stream(vec![0u8; 4096])?, nearest, links))
        });
        relist(&dir, &key, &extensions, &state, &events).await;
        let (mut stream, nearest, links) = match watching {
            Ok(watching) => watching,
            Err(err) => {
                let err = Some(err.to_string());
                if err != warned {
                    let why = err.as_deref().unwrap_or_default();
                    warn!("cannot watch {}: {why}; its listing will not follow changes", dir.display());
                    warned = err;
                }
                if mounts.is_none() {
                    return;
                }
                mounts_changed(mounts.as_ref()).await;
                continue;
            }
        };
        warned = None;
        // The child may have appeared between the failed watch and the ancestor's.
        if nearest.child.as_ref().is_some_and(|child| nearest.at.join(child).exists()) {
            continue;
        }

        let mut burst = crate::debounce::Burst::default();
        loop {
            tokio::select! {
                event = stream.next() => {
                    match event {
                        Some(Ok(event)) => {
                            // An overflow may have dropped any of the events below, so it starts over too.
                            let lost = event.mask.intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF
                                | EventMask::IGNORED | EventMask::Q_OVERFLOW);
                            let relinked = links.iter().any(|(watch, link)| {
                                *watch == event.wd && event.name.as_deref() == Some(link.as_os_str())
                            });
                            if lost || relinked {
                                break;
                            }
                            match &nearest.child {
                                _ if event.wd != nearest.watch => {}
                                Some(child) if event.name.as_deref() == Some(child.as_os_str()) => break,
                                Some(_) => {}
                                None => burst.bump(RELIST_DEBOUNCE),
                            }
                        }
                        Some(Err(err)) => {
                            warn!("inotify read on {} failed: {err}", dir.display());
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        None => return,
                    }
                }
                () = mounts_changed(mounts.as_ref()) => {
                    // Blocking: the path may be on a network drive that stopped answering.
                    let at = nearest.at.clone();
                    let now = tokio::task::spawn_blocking(move || identity(&at)).await;
                    // Any other error may pass, as on a network drive that is away: the watch still stands.
                    let moved = match now {
                        Ok(Ok(now)) => nearest.identity != Some(now),
                        Ok(Err(err)) => is_missing(&err),
                        Err(_) => false,
                    };
                    if moved {
                        break;
                    }
                }
                _ = tokio::time::sleep_until(burst.at().unwrap_or_else(tokio::time::Instant::now)), if burst.at().is_some() => {
                    burst = crate::debounce::Burst::default();
                    relist(&dir, &key, &extensions, &state, &events).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::dispatcher;

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    #[test]
    fn an_empty_extension_list_matches_everything_and_a_filled_one_folds_case() {
        assert!(matches_extension("a.JPG", &[]));
        assert!(matches_extension("README", &[]));
        let jpg = vec!["jpg".to_string()];
        assert!(matches_extension("a.JPG", &jpg));
        assert!(!matches_extension("a.png", &jpg));
        assert!(!matches_extension("README", &jpg));
    }

    #[test]
    fn a_listing_skips_hidden_files_and_folders_filters_by_extension_and_sorts_by_name_folded() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "b.jpg");
        touch(dir.path(), "A.png");
        std::fs::write(dir.path().join("c.txt"), b"12345").unwrap();
        std::os::unix::fs::symlink(dir.path().join("c.txt"), dir.path().join("link.txt")).unwrap();
        touch(dir.path(), ".hidden.jpg");
        std::fs::create_dir(dir.path().join("sub.jpg")).unwrap();
        let all = list_folder(dir.path(), &[]).unwrap();
        let names: Vec<&str> = all.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["A.png", "b.jpg", "c.txt", "link.txt"]);
        assert_eq!(all[0].path, dir.path().join("A.png").to_string_lossy());
        assert!(all[0].modified > 0);
        assert_eq!((all[0].size, all[2].size, all[3].size), (1, 5, 5), "a symlink reports its target's size");

        let images = list_folder(dir.path(), &["jpg".to_string(), "png".to_string()]).unwrap();
        let names: Vec<&str> = images.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["A.png", "b.jpg"]);
    }

    /// Waits for `want(snapshot)` across pushes, bounded so a missed event fails instead of hanging.
    async fn until(
        controller: &FoldersController,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>,
        key: &str,
        want: impl Fn(&Folder) -> bool,
    ) {
        let wait = async {
            while !controller.snapshot().watched.get(key).is_some_and(&want) {
                rx.recv().await.expect("controller dropped");
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the listing never reached the wanted state");
    }

    #[tokio::test]
    async fn dispatch_routes_watch_with_folded_extensions_and_unwatch_and_drops_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "a.jpg");
        touch(dir.path(), "b.png");
        let key = dir.path().to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new(PathBuf::new(), tx);
        let dispatch = dispatcher(shared::Capability::Folders, super::super::dispatch, &controller);

        dispatch("watch", vec!["relative/path".into(), serde_json::json!([])]);
        dispatch("watch", vec![key.clone().into(), 7.into()]);
        dispatch("nonsense", vec![key.clone().into()]);
        assert!(controller.snapshot().watched.is_empty());

        dispatch("watch", vec![key.clone().into(), serde_json::json!([".JPG"])]);
        until(&controller, &mut rx, &key, |folder| folder.ready).await;
        let names: Vec<String> = controller.snapshot().watched[&key].entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["a.jpg"], "`.JPG` matches as `jpg`");

        dispatch("unwatch", vec![key.clone().into(), true.into()]);
        assert!(controller.snapshot().watched.contains_key(&key), "a surplus argument refuses the unwatch");
        dispatch("unwatch", vec![key.clone().into()]);
        assert!(controller.snapshot().watched.is_empty());
    }

    #[tokio::test]
    async fn a_missing_folder_is_listed_once_it_appears_even_several_levels_down() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        let key = dir.to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new(PathBuf::new(), tx);

        controller.watch(&key, vec![]);
        until(&controller, &mut rx, &key, |folder| folder.ready && folder.error.is_some()).await;

        std::fs::create_dir_all(&dir).unwrap();
        touch(&dir, "one.jpg");
        until(&controller, &mut rx, &key, |folder| folder.error.is_none() && folder.entries.len() == 1).await;
    }

    #[tokio::test]
    async fn a_deleted_folder_reports_the_error_then_lists_again_when_it_is_recreated() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("walls");
        std::fs::create_dir(&dir).unwrap();
        touch(&dir, "one.jpg");
        let key = dir.to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new(PathBuf::new(), tx);
        controller.watch(&key, vec![]);
        until(&controller, &mut rx, &key, |folder| folder.entries.len() == 1).await;

        std::fs::remove_dir_all(&dir).unwrap();
        until(&controller, &mut rx, &key, |folder| folder.error.is_some() && folder.entries.is_empty()).await;

        std::fs::create_dir(&dir).unwrap();
        touch(&dir, "two.jpg");
        until(&controller, &mut rx, &key, |folder| folder.error.is_none() && folder.entries.len() == 1).await;
    }

    /// Each link on the way counts: the one retargeted, the one its target goes through, and one
    /// that names nothing yet.
    #[tokio::test]
    async fn a_retargeted_or_dangling_link_on_the_path_is_followed() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        for theme in ["a", "b", "c"] {
            std::fs::create_dir_all(at(theme).join("walls")).unwrap();
            touch(&at(theme).join("walls"), &format!("{theme}.jpg"));
        }
        symlink("a", at("theme")).unwrap();
        symlink("theme", at("current")).unwrap();
        let key = at("current/walls").to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new(PathBuf::new(), tx);
        controller.watch(&key, vec![]);
        let shows = |name: &'static str| {
            move |folder: &Folder| folder.error.is_none() && folder.entries.iter().map(|e| &e.name).eq([name])
        };
        until(&controller, &mut rx, &key, shows("a.jpg")).await;

        for (link, target, shown) in [("theme", "b", "b.jpg"), ("current", "c", "c.jpg")] {
            symlink(target, at("new")).unwrap();
            std::fs::rename(at("new"), at(link)).unwrap();
            until(&controller, &mut rx, &key, shows(shown)).await;
        }

        std::fs::create_dir(at("later")).unwrap();
        symlink("later/d", at("new")).unwrap();
        std::fs::rename(at("new"), at("current")).unwrap();
        until(&controller, &mut rx, &key, |folder| folder.error.is_some()).await;
        std::fs::create_dir_all(at("later/d/walls")).unwrap();
        touch(&at("later/d/walls"), "d.jpg");
        until(&controller, &mut rx, &key, shows("d.jpg")).await;
    }

    const MOUNTS_ENV: &str = "MANTLE_TEST_MOUNTS_CHILD";

    /// Runs the ignored test `child` in a copy of this test binary with its own user and mount
    /// namespace, where mounting is allowed and, unlike for root, a mode of 0 refuses.
    fn run_in_namespace(child: &str) {
        let namespace = || {
            let mut command = std::process::Command::new("unshare");
            command.args(["-Urm", "setpriv", "--bounding-set=-dac_override,-dac_read_search"]);
            command
        };
        if !namespace().arg("true").output().is_ok_and(|output| output.status.success()) {
            return eprintln!("skipped: user namespaces are not allowed here");
        }
        let child = format!("capabilities::folders::controller::tests::{child}");
        let mut command = namespace();
        command.arg(std::env::current_exe().unwrap()).args([&child, "--exact", "--ignored", "--nocapture"]);
        let output = command.env(MOUNTS_ENV, "1").output().unwrap();
        let log = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
    }

    fn mount(at: &Path) {
        let mounted = std::process::Command::new("mount").args(["-t", "tmpfs", "tmpfs"]).arg(at).status();
        assert!(mounted.unwrap().success());
    }

    #[test]
    fn a_drive_mounted_over_a_watched_folder_or_above_a_missing_one_lists() {
        run_in_namespace("mounts_child");
    }

    #[test]
    fn an_unrelated_mount_leaves_a_folder_that_cannot_be_read_now_alone() {
        run_in_namespace("unrelated_mount_child");
    }

    #[tokio::test]
    #[ignore = "run by a_drive_mounted_over_a_watched_folder_or_above_a_missing_one_lists"]
    async fn mounts_child() {
        use std::os::unix::fs::DirBuilderExt;
        if std::env::var_os(MOUNTS_ENV).is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new("/proc".into(), tx);
        // The watched folder on the drive, and whether the mount point is there first. If not, it is
        // made as udisks makes it: unreadable until the drive covers it.
        for (drive, inside, ready) in
            [("nas", "", true), ("usb", "walls", true), ("udisks", "", false), ("udisks2", "walls", false)]
        {
            let drive = root.path().join(drive);
            let folder = if inside.is_empty() { drive.clone() } else { drive.join(inside) };
            let key = folder.to_string_lossy().into_owned();
            if ready {
                std::fs::create_dir(&drive).unwrap();
            }
            controller.watch(&key, vec![]);
            let missing = !ready || !inside.is_empty();
            until(&controller, &mut rx, &key, |folder| folder.ready && folder.error.is_some() == missing).await;
            if !ready {
                std::fs::DirBuilder::new().mode(0o0).create(&drive).unwrap();
                let refused = |folder: &Folder| folder.error.as_ref().is_some_and(|err| err.contains("denied"));
                until(&controller, &mut rx, &key, refused).await;
            }
            mount(&drive);
            std::fs::create_dir_all(&folder).unwrap();
            touch(&folder, "one.jpg");
            until(&controller, &mut rx, &key, |folder| folder.error.is_none() && folder.entries.len() == 1).await;
        }
    }

    /// Permission stands in for a network share that answers with errors: `stat` fails, but not
    /// because the folder is gone.
    #[tokio::test]
    #[ignore = "run by an_unrelated_mount_leaves_a_folder_that_cannot_be_read_now_alone"]
    async fn unrelated_mount_child() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os(MOUNTS_ENV).is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (share, drive) = (root.path().join("share"), root.path().join("drive"));
        let walls = share.join("walls");
        std::fs::create_dir_all(&walls).unwrap();
        std::fs::create_dir(&drive).unwrap();
        touch(&walls, "one.jpg");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new("/proc".into(), tx);
        let [key, unrelated] = [&walls, &drive].map(|path| path.to_string_lossy().into_owned());
        controller.watch(&key, vec![]);
        until(&controller, &mut rx, &key, |folder| folder.entries.len() == 1).await;
        controller.watch(&unrelated, vec![]);
        until(&controller, &mut rx, &unrelated, |folder| folder.ready).await;

        let allow = |mode| std::fs::set_permissions(&share, std::fs::Permissions::from_mode(mode)).unwrap();
        allow(0o0);
        mount(&drive);
        touch(&drive, "other.jpg");
        until(&controller, &mut rx, &unrelated, |folder| folder.entries.len() == 1).await;
        assert_eq!(controller.snapshot().watched[&key].entries.len(), 1, "the listing stands");
        allow(0o755);
        touch(&walls, "two.jpg");
        until(&controller, &mut rx, &key, |folder| folder.entries.len() == 2).await;
    }

    #[tokio::test]
    async fn unwatching_a_dropped_folder_keeps_retained_watch_ready() {
        let root = tempfile::tempdir().unwrap();
        let dir_a = root.path().join("a");
        let dir_b = root.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        touch(&dir_a, "one.jpg");
        touch(&dir_b, "one.png");
        let key_a = dir_a.to_string_lossy().into_owned();
        let key_b = dir_b.to_string_lossy().into_owned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = FoldersController::new(PathBuf::new(), tx);

        controller.watch(&key_a, vec!["jpg".to_string()]);
        controller.watch(&key_b, vec!["png".to_string()]);
        until(&controller, &mut rx, &key_a, |folder| folder.ready && folder.entries.len() == 1).await;
        until(&controller, &mut rx, &key_b, |folder| folder.ready && folder.entries.len() == 1).await;
        while rx.try_recv().is_ok() {}

        // Reconciled reload A+B -> A: B stops, A keeps `ready = true` and its existing listing.
        controller.unwatch(&key_b);
        controller.watch(&key_a, vec!["jpg".to_string()]);
        let after = controller.snapshot();
        assert!(!after.watched.contains_key(&key_b));
        assert!(after.watched[&key_a].ready);
        assert_eq!(after.watched[&key_a].entries.len(), 1);

        // Changes in kept A still arrive.
        while rx.try_recv().is_ok() {}
        touch(&dir_a, "two.jpg");
        until(&controller, &mut rx, &key_a, |folder| folder.entries.len() == 2).await;
    }
}
