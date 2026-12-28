//! What identifies a file across draws: its revision, and whether its failure was already reported.

use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::sys::inotify::WatchDescriptor;
use rustc_hash::FxHashMap as HashMap;

use super::watch::Watcher;

/// File revision at a stable path (ADR-0031 deferred item): tray updates reuse
/// `tray/{name}.png` in the instance dir, with no revision suffix. Use mtime and length, not a
/// content hash: tmpfs mtime is nanosecond-precise, length is free, and hashing reads the file to
/// decide whether to read it. Unstatable files use the default, so *missing* files retry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FileVersion {
    pub(super) mtime_secs: i64,
    pub(super) mtime_nanos: i64,
    pub(super) len: u64,
}

impl FileVersion {
    /// ponytail: system assets under /usr, /nix, /var/lib/flatpak, or /opt are static.
    /// Skipping stat avoids thousands of redundant filesystem queries per second for theme icons.
    fn is_static(path: &Path) -> bool {
        path.starts_with("/usr")
            || path.starts_with("/nix")
            || path.starts_with("/var/lib/flatpak")
            || path.starts_with("/opt")
    }

    pub fn read(path: &Path) -> Self {
        if Self::is_static(path) {
            return FileVersion::default();
        }
        let Ok(metadata) = std::fs::metadata(path) else {
            return FileVersion::default();
        };
        let modified = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
        FileVersion {
            mtime_secs: modified.map(|d| d.as_secs() as i64).unwrap_or(-1),
            mtime_nanos: modified.map(|d| i64::from(d.subsec_nanos())).unwrap_or(-1),
            len: metadata.len(),
        }
    }
}

/// How long the stat of a path inotify cannot watch is trusted (ADR-0371).
/// ponytail: each polled path keeps two wakes a second.
const STALE_AFTER: Duration = Duration::from_millis(500);

/// A remembered stat and its directory watch, `None` while polled.
struct Stat {
    at: Instant,
    version: FileVersion,
    watch: Option<WatchDescriptor>,
}

/// Per-path [`FileVersion`] memo, so a draw does not stat its file. A watched path is trusted until
/// an event names it; a polled one until [`VersionCache::changed`] re-stats it.
pub(super) struct VersionCache {
    stats: HashMap<PathBuf, Stat>,
    watcher: Option<Watcher>,
}

impl Default for VersionCache {
    fn default() -> Self {
        Self { stats: HashMap::default(), watcher: Watcher::new() }
    }
}

impl VersionCache {
    pub(super) fn read(&mut self, path: &Path, now: Instant) -> FileVersion {
        if FileVersion::is_static(path) {
            return FileVersion::default();
        }
        if let Some(stat) = self.stats.get(path) {
            return stat.version;
        }
        // Watched before the stat, so a write between the two is an event rather than lost.
        let watch = self.watcher.as_mut().and_then(|watcher| watcher.watch(path));
        let version = FileVersion::read(path);
        self.stats.insert(path.to_path_buf(), Stat { at: now, version, watch });
        version
    }

    /// The remembered version of `path`, without a stat.
    pub(super) fn get(&self, path: &Path) -> Option<FileVersion> {
        self.stats.get(path).map(|stat| stat.version)
    }

    pub(super) fn len(&self) -> usize {
        self.stats.len()
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.stats.keys()
    }

    /// Drops `path`, releasing its share of each directory watch.
    pub(super) fn forget(&mut self, path: &Path) {
        if let Some(Stat { watch: Some(_), .. }) = self.stats.remove(path)
            && let Some(watcher) = self.watcher.as_mut()
        {
            watcher.unwatch(path);
        }
    }

    /// The inotify descriptor for the poll loop, which has nothing to wait for without one.
    pub(super) fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.watcher.as_ref().map(Watcher::fd)
    }

    /// When [`VersionCache::changed`] next has a polled stat to renew, for the poll loop's timeout.
    pub(super) fn due(&self) -> Option<Instant> {
        self.stats.values().filter(|stat| stat.watch.is_none()).map(|stat| stat.at + STALE_AFTER).min()
    }

    /// The remembered paths whose file changed since their last stat: those an event named or whose
    /// watch ended, and polled ones past their window. That is the repaint cue: an unchanged file
    /// costs a stat, never a paint.
    pub(super) fn changed(&mut self, now: Instant) -> Vec<PathBuf> {
        let mut suspects = Vec::new();
        // ponytail: drained every turn, one `EAGAIN` read when nothing happened, instead of
        // threading the fd's readiness from the poll down here.
        if let Some(watcher) = self.watcher.as_mut() {
            let drained = watcher.drain();
            for path in &drained.lost {
                if let Some(stat) = self.stats.get_mut(path) {
                    stat.watch = None;
                }
            }
            suspects.extend(drained.touched.into_iter().chain(drained.lost));
        }
        let stale = |stat: &Stat| stat.watch.is_none() && now.saturating_duration_since(stat.at) >= STALE_AFTER;
        suspects.extend(self.stats.iter().filter(|(_, stat)| stale(stat)).map(|(path, _)| path.clone()));
        let mut changed = Vec::new();
        for path in suspects {
            let Some(stat) = self.stats.get_mut(&path) else { continue };
            // Re-watch polled/lost paths and touched paths (a touched symlink may have re-pointed,
            // become dangling, or replaced a regular file).
            stat.watch = self.watcher.as_mut().and_then(|watcher| watcher.watch(&path));
            let fresh = FileVersion::read(&path);
            stat.at = now;
            if fresh != stat.version {
                stat.version = fresh;
                changed.push(path);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A theme switcher re-points `current`, itself reached here through a second link.
    #[test]
    fn re_pointing_a_directory_link_above_a_file_is_the_cue_without_polling() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        for (theme, text) in [("a", "one"), ("b", "three"), ("c", "fourteen")] {
            std::fs::create_dir_all(at("themes").join(theme)).unwrap();
            std::fs::write(at("themes").join(theme).join("wall.png"), text).unwrap();
        }
        symlink(at("themes/a"), at("current")).unwrap();
        symlink("current/", at("shell")).unwrap();
        symlink(at("shell/wall.png"), at("link.png")).unwrap();
        let re_point = |name: &str, target: &Path| {
            symlink(target, at("new")).unwrap();
            std::fs::rename(at("new"), at(name)).unwrap();
        };

        let (mut cache, t0) = (VersionCache::default(), Instant::now());
        let paths = [at("link.png"), at("shell/wall.png")];
        paths.iter().for_each(|path| {
            cache.read(path, t0);
        });
        let mut cued = || {
            let mut changed = cache.changed(t0);
            changed.sort();
            (changed, cache.due())
        };
        assert_eq!(cued(), (vec![], None));
        re_point("current", &at("themes/b"));
        assert_eq!(cued(), (paths.to_vec(), None), "the inner link");
        std::fs::write(at("themes/a/wall.png"), "ignored").unwrap();
        assert_eq!(cued(), (vec![], None), "the old directory is no longer watched");
        re_point("shell", &at("themes/c"));
        assert_eq!(cued(), (paths.to_vec(), None), "the outer link");
    }

    #[test]
    fn a_symlinked_file_owes_no_wake_and_its_targets_edit_is_the_cue() {
        let (link_dir, dir1, dir2) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let target1 = dir1.path().join("a.png");
        let target2 = dir2.path().join("b.png");
        let link = link_dir.path().join("wall.png");
        std::fs::write(&target1, "one").unwrap();
        std::fs::write(&target2, "fourteen").unwrap();
        std::os::unix::fs::symlink(&target1, &link).unwrap();

        let (mut cache, t0) = (VersionCache::default(), Instant::now());
        cache.read(&link, t0);
        assert_eq!(cache.due(), None, "a watched symlink owes no poll wake");

        std::fs::write(&target1, "three").unwrap();
        assert_eq!(cache.changed(t0), std::slice::from_ref(&link), "editing the target cues the link");
        assert_eq!(cache.due(), None);

        // Re-pointing to another directory updates the target watch and releases the old one.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&target2, &link).unwrap();
        assert_eq!(cache.changed(t0), std::slice::from_ref(&link), "re-pointing cues the link");
        assert_eq!(cache.due(), None);

        std::fs::write(&target1, "ignored-old").unwrap();
        assert!(cache.changed(t0).is_empty(), "the old target is no longer watched");

        std::fs::write(&target2, "new-target-edit").unwrap();
        assert_eq!(cache.changed(t0), std::slice::from_ref(&link), "editing the new target cues the link");
        assert_eq!(cache.due(), None);

        // Re-pointing to a dangling target falls back to polling, then re-watches when it appears.
        let missing = dir2.path().join("missing.png");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        assert_eq!(cache.changed(t0), std::slice::from_ref(&link));
        assert_eq!(cache.due(), Some(t0 + STALE_AFTER), "dangling symlink is polled");

        std::fs::write(&missing, "appeared").unwrap();
        assert_eq!(cache.changed(t0 + STALE_AFTER), std::slice::from_ref(&link));
        assert_eq!(cache.due(), None, "re-watched once the target exists");
    }
}
