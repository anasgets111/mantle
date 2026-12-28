//! Which remembered image files changed on disk, from inotify on their parent directories
//! (ADR-0371). A directory watch sees an in-place edit, an atomic rename over the file, a delete,
//! and a file that did not exist yet; a watch on the file itself would follow the replaced inode.
//! ponytail: a busy parent ($HOME, ~/Downloads) wakes the loop on unrelated events, each a read
//! that names no path; upgrade by polling a directory's paths once its events flood.

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use rustc_hash::FxHashMap as HashMap;
use shared::warn;

/// Writes, renames, creates, deletes, `touch`, and the directory moving away.
const MASK: AddWatchFlags = AddWatchFlags::IN_CLOSE_WRITE
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_MOVED_FROM)
    .union(AddWatchFlags::IN_CREATE)
    .union(AddWatchFlags::IN_DELETE)
    .union(AddWatchFlags::IN_ATTRIB)
    .union(AddWatchFlags::IN_MOVE_SELF)
    .union(AddWatchFlags::IN_ONLYDIR);

#[derive(Debug, Default, PartialEq)]
pub(super) struct Drained {
    /// Watched paths an event named, to re-stat.
    pub touched: Vec<PathBuf>,
    /// Paths whose watch ended, now unwatched: the caller re-stats and re-watches them.
    pub lost: Vec<PathBuf>,
}

pub(super) struct Watcher {
    inotify: Inotify,
    /// Each watch's paths, its refcount, each with the name its events carry there; keyed by
    /// descriptor, which two spellings of a directory share.
    dirs: HashMap<WatchDescriptor, Vec<(PathBuf, OsString)>>,
    warned: bool,
}

impl Watcher {
    /// `None`, with one warning, where inotify is unavailable; every path is then polled.
    pub(super) fn new() -> Option<Self> {
        match Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC) {
            Ok(inotify) => Some(Self { inotify, dirs: HashMap::default(), warned: false }),
            Err(err) => {
                warn!("inotify unavailable ({err}); image files are re-checked by stat twice a second");
                None
            }
        }
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.inotify.as_fd()
    }

    /// Watches `path`'s directory for it, or `None` to poll it: a dangling symlink, a directory
    /// that does not exist yet, or a refused watch. Each link on the way, the file's own or a
    /// directory's above it, is heard re-pointed from its own directory.
    pub(super) fn watch(&mut self, path: &Path) -> Option<WatchDescriptor> {
        let Some(watches) = self.watch_hops(path) else {
            self.unwatch(path);
            return None;
        };
        // Drop any stale watch entries for `path` (e.g., an old symlink target) without touching
        // the newly kept ones, so active directory watches are never briefly removed.
        self.dirs.retain(|wd, paths| {
            paths.retain(|(watched, here)| {
                watched != path || watches.iter().any(|(kept, name)| kept == wd && name == here)
            });
            if paths.is_empty() {
                let _ = self.inotify.rm_watch(*wd);
            }
            !paths.is_empty()
        });
        watches.first().map(|(wd, _)| *wd)
    }

    /// `path`'s own watch, then one for each symlink its lookup follows and for a linked file's target.
    fn watch_hops(&mut self, path: &Path) -> Option<Vec<(WatchDescriptor, OsString)>> {
        let own = self.watch_at(path, path)?;
        let mut links = Vec::new();
        let mut hops = vec![path.to_path_buf()];
        while let Some(hop) = hops.pop() {
            for link in hop.ancestors().filter(|at| at.is_symlink()) {
                // Watched before it is read, so a re-point between the two still queues an event.
                let watch = self.watch_at(path, link)?;
                // Two hops share a link, and a loop comes back to one.
                if !links.contains(&watch) {
                    links.push(watch);
                    // Rebuilt from its components: a target's trailing slash would hide a link there.
                    hops.push(link.parent()?.join(std::fs::read_link(link).ok()?).components().collect());
                }
            }
        }
        if path.is_symlink() {
            links.push(self.watch_at(path, &std::fs::canonicalize(path).ok()?)?);
        }
        links.insert(0, own);
        Some(links)
    }

    /// Watches `at`'s directory for `path`, whose events there carry `at`'s name.
    fn watch_at(&mut self, path: &Path, at: &Path) -> Option<(WatchDescriptor, OsString)> {
        let name = at.file_name()?.to_owned();
        let dir = at.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let wd = match self.inotify.add_watch(dir, MASK) {
            Ok(wd) => wd,
            // Missing or unreadable: so is the file, and polling sees it appear.
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::EACCES) => return None,
            Err(err) => {
                if !std::mem::replace(&mut self.warned, true) {
                    warn!(
                        "cannot watch {} ({err}; ENOSPC is fs.inotify.max_user_watches); its image files and any others refused are re-checked by stat twice a second",
                        dir.display()
                    );
                }
                return None;
            }
        };
        let paths = self.dirs.entry(wd).or_default();
        if !paths.iter().any(|(watched, here)| watched == path && *here == name) {
            paths.push((path.to_path_buf(), name.clone()));
        }
        Some((wd, name))
    }

    /// Releases `path`'s share of each watch, removing a watch with its last path.
    pub(super) fn unwatch(&mut self, path: &Path) {
        self.dirs.retain(|wd, paths| {
            paths.retain(|(watched, _)| watched != path);
            if paths.is_empty() {
                // EINVAL: the kernel already ended it, and its `IN_IGNORED` is still queued.
                let _ = self.inotify.rm_watch(*wd);
            }
            !paths.is_empty()
        });
    }

    /// Reads every queued event without blocking.
    pub(super) fn drain(&mut self) -> Drained {
        let (mut drained, mut overflow) = (Drained::default(), false);
        loop {
            match self.inotify.read_events() {
                Ok(events) => {
                    for event in events {
                        overflow |= event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW);
                        self.map(event.wd, event.mask, event.name.as_deref(), &mut drained);
                    }
                }
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => break,
                Err(err) => {
                    warn!("reading inotify failed ({err}); treating every watched image file as changed");
                    overflow = true;
                    break;
                }
            }
        }
        if overflow {
            self.lose_all(&mut drained);
        }
        drained
    }

    /// Drops every watch (e.g. after `IN_Q_OVERFLOW`) and records each path once in `out.lost`.
    fn lose_all(&mut self, out: &mut Drained) {
        for (wd, paths) in self.dirs.drain() {
            let _ = self.inotify.rm_watch(wd);
            for (path, _) in paths {
                if !out.lost.contains(&path) {
                    out.lost.push(path);
                }
            }
        }
    }

    /// One event's effect. An unknown descriptor (an overflow's too) is a released watch, whose
    /// queued events and `IN_IGNORED` still arrive.
    fn map(&mut self, wd: WatchDescriptor, mask: AddWatchFlags, name: Option<&std::ffi::OsStr>, out: &mut Drained) {
        if mask.intersects(AddWatchFlags::IN_IGNORED | AddWatchFlags::IN_MOVE_SELF) {
            if let Some(paths) = self.dirs.remove(&wd) {
                let _ = self.inotify.rm_watch(wd);
                for (path, _) in paths {
                    // A symlink's other watches go with this one; the caller watches them all again.
                    self.unwatch(&path);
                    if !out.lost.contains(&path) {
                        out.lost.push(path);
                    }
                }
            }
            return;
        }
        let (Some(paths), Some(name)) = (self.dirs.get(&wd), name) else { return };
        for (path, _) in paths.iter().filter(|(_, here)| here == name) {
            if !out.touched.contains(path) {
                out.touched.push(path.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::calls::poll_until;

    #[test]
    fn a_directory_is_watched_once_for_all_its_paths_and_released_with_the_last() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut watcher = Watcher::new().unwrap();
        let [one, two, other] = [a.path().join("1.png"), a.path().join("2.png"), b.path().join("x.png")];
        let first = watcher.watch(&one).unwrap();
        assert_eq!(watcher.watch(&two), Some(first), "one watch per directory");
        assert_ne!(watcher.watch(&other), Some(first));
        assert_eq!(watcher.dirs.len(), 2);

        watcher.unwatch(&one);
        assert_eq!(watcher.dirs.len(), 2, "2.png still holds its directory");
        watcher.unwatch(&two);
        assert_eq!(watcher.dirs.len(), 1, "the last path releases it");
        std::fs::write(&two, "x").unwrap();
        assert_eq!(watcher.drain(), Drained::default(), "a released watch reports nothing");
    }

    #[test]
    fn losing_one_watch_of_a_symlink_releases_its_pair_and_avoids_duplicate_lost_entries() {
        let (link_dir, target_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let target = target_dir.path().join("target.png");
        let link = link_dir.path().join("link.png");
        std::fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut watcher = Watcher::new().unwrap();
        let link_wd = watcher.watch(&link).unwrap();
        assert_eq!(watcher.dirs.len(), 2);
        let target_wd = *watcher.dirs.keys().find(|wd| **wd != link_wd).unwrap();

        // Removing the target directory drops target_wd via IN_IGNORED and releases link_wd too.
        std::fs::remove_file(&target).unwrap();
        std::fs::remove_dir(target_dir.path()).unwrap();
        // `IN_IGNORED` waits until no one else (another process too) holds the removed directory.
        let (polled, lost) = (std::cell::RefCell::new(&mut watcher), std::cell::RefCell::new(Vec::new()));
        poll_until(|| lost.borrow_mut().extend(polled.borrow_mut().drain().lost), || polled.borrow().dirs.is_empty());
        assert_eq!(lost.into_inner(), std::slice::from_ref(&link), "paired link watch was also released");

        // Re-create target and re-watch cleanly; simulate both descriptors receiving IN_IGNORED in one batch.
        std::fs::create_dir(target_dir.path()).unwrap();
        std::fs::write(&target, "y").unwrap();
        let link_wd2 = watcher.watch(&link).unwrap();
        let target_wd2 = *watcher.dirs.keys().find(|wd| **wd != link_wd2).unwrap();
        assert_ne!(target_wd2, target_wd);

        let mut out = Drained::default();
        watcher.map(link_wd2, AddWatchFlags::IN_IGNORED, None, &mut out);
        watcher.map(target_wd2, AddWatchFlags::IN_IGNORED, None, &mut out);
        assert_eq!(out.lost, std::slice::from_ref(&link));
        assert!(watcher.dirs.is_empty());

        // Overflow (lose_all) also drops both watches and deduplicates `link` in `lost`.
        watcher.watch(&link).unwrap();
        let mut overflow_out = Drained::default();
        watcher.lose_all(&mut overflow_out);
        assert_eq!(overflow_out.lost, std::slice::from_ref(&link));
        assert!(watcher.dirs.is_empty());
    }
}
