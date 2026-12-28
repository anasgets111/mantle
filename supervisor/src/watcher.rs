//! Supervisor-side config-file watcher (`CONTEXT.md`, Watcher; ADR-0047 decision 3).
//!
//! Watches the whole config directory tree (`~/.config/mantle/` by default), not just `shell.lua`,
//! for `.lua` and `.frag` changes. Coalesces save bursts (`CREATE`+`CLOSE_WRITE`, or atomic-save
//! `MOVED_TO`) and triggers after the debounce window since the last relevant event, capped at
//! [`MAX_WAIT`](crate::debounce::MAX_WAIT). Watches directories, not inodes, because atomic-save
//! editors unlink/recreate files.
//!
//! inotify has no recursive mode, so add one watch per directory and map `WatchDescriptor` to path.
//! Later directories get a watch on `CREATE` and are walked if non-empty (`mkdir -p a/b/c`); one that
//! arrives with config files in it counts as a change.
//!
//! A `path -> hash` map (ADR-0047 decision 3) rejects byte-identical saves, which editors often
//! truncate/rewrite; debounce only collapses one burst. Deleted files always count.
//!
//! A checkout that takes the whole config directory away, or a rename of it, leaves the tree that
//! comes back with new inodes and no watch to announce them. The root's own watch reporting it gone
//! therefore drops every watch and re-adds the root on a timer.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask, Watches};
use shared::{debug, warn};
use tokio::sync::mpsc;

/// Handled inotify kinds: create, atomic-save rename in/out (including delete-via-rename),
/// delete, completed write, and the root renamed away. `MODIFY` fires per `write()` and would hash
/// half-written files; `CLOSE_WRITE` follows it with the whole file.
pub(crate) fn watch_mask() -> WatchMask {
    WatchMask::CREATE
        | WatchMask::MOVED_TO
        | WatchMask::MOVED_FROM
        | WatchMask::DELETE
        | WatchMask::CLOSE_WRITE
        | WatchMask::MOVE_SELF
}

/// Watches `dir` and recursively covers current subdirectories, including later directories walked
/// from `spawn_watcher`'s `ISDIR` arm. `wd_to_dir` expands bare descriptors to paths. Each call has
/// its own `visited` set, so deleted/recreated directories are walked again.
fn watch_tree(watches: &mut Watches, wd_to_dir: &mut HashMap<WatchDescriptor, PathBuf>, dir: &Path) -> io::Result<()> {
    walk(watches, wd_to_dir, &mut HashSet::new(), dir)
}

/// One [`watch_tree`] walk. `visited` holds canonical paths and stops symlink cycles.
fn walk(
    watches: &mut Watches,
    wd_to_dir: &mut HashMap<WatchDescriptor, PathBuf>,
    visited: &mut HashSet<PathBuf>,
    dir: &Path,
) -> io::Result<()> {
    if !visited.insert(dir.canonicalize()?) {
        return Ok(()); // a link back to somewhere this walk has already covered.
    }
    let wd = watches.add(dir, watch_mask())?;
    wd_to_dir.insert(wd, dir.to_path_buf());

    // Report and skip unreadable subdirectories; startup must not fail for one. The requested root
    // `add` remains fatal.
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            warn!("cannot list {}: {err}; changes inside it will not reload", dir.display());
            return Ok(());
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `file_type()` would skip symlinked `widgets -> ~/dotfiles/mantle/widgets`; `metadata()`
        // follows the link.
        if !path.is_dir() {
            continue;
        }
        if let Err(err) = walk(watches, wd_to_dir, visited, &path) {
            warn!("cannot watch {}: {err}; changes inside it will not reload", path.display());
        }
    }
    Ok(())
}

/// Forgets `dir` and descendants, reporting whether a hashed file was removed. Directory rename
/// emits one `MOVED_FROM`, not child deletes; without this, watches leak toward
/// `fs.inotify.max_user_watches` and recreated identical files keep stale hashes. `rm -rf` emits
/// per-file deletes; `git stash`/`git checkout` hit this. Report hashed files only; an untouched
/// directory was never hashed, so its removal waits for the next edit.
fn forget_subtree(
    watches: &mut Watches,
    wd_to_dir: &mut HashMap<WatchDescriptor, PathBuf>,
    hashes: &mut HashMap<PathBuf, u64>,
    dir: &Path,
) -> bool {
    let doomed: Vec<WatchDescriptor> =
        wd_to_dir.iter().filter(|(_, watched)| watched.starts_with(dir)).map(|(wd, _)| wd.clone()).collect();
    for wd in doomed {
        // Kernel already invalidated this watch, typically by deletion.
        wd_to_dir.remove(&wd);
        let _ = watches.remove(wd);
    }
    let known = hashes.len();
    hashes.retain(|path, _| !path.starts_with(dir));
    known != hashes.len()
}

/// `.frag` for a `shader` node, whose list only a pass rebuilds (ADR-0253).
fn is_config(path: &Path) -> bool {
    matches!(path.extension().and_then(OsStr::to_str), Some("lua" | "frag"))
}

/// Whether `dir` itself, not its subdirectories, has a config file.
fn holds_config(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().any(|entry| is_config(&entry.path())))
}

/// Hashes current contents, or `None` if delete/move won the race. `DefaultHasher` is neither
/// specified nor cryptographic; neither matters here.
fn hash_file(path: &Path) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    std::fs::read(path).ok()?.hash(&mut hasher);
    Some(hasher.finish())
}

/// How often to re-add the root once the config tree has vanished; see the module comment.
const REWATCH_RETRY: Duration = Duration::from_secs(1);

/// Drops every watch and hash once the root is gone, and returns when to try re-adding it.
fn lose_root(
    watches: &mut Watches,
    wd_to_dir: &mut HashMap<WatchDescriptor, PathBuf>,
    hashes: &mut HashMap<PathBuf, u64>,
) -> tokio::time::Instant {
    for (wd, _) in wd_to_dir.drain() {
        let _ = watches.remove(wd);
    }
    hashes.clear();
    tokio::time::Instant::now() + REWATCH_RETRY
}

/// Watches `dir`'s tree for `.lua` and `.frag` changes, debounced by `debounce`, and emits one `()` per settled
/// burst. See the module comment for irrelevant events.
pub fn spawn_watcher(dir: &Path, debounce: Duration) -> io::Result<mpsc::UnboundedReceiver<()>> {
    let inotify = Inotify::init()?;
    let mut watches = inotify.watches();
    let mut wd_to_dir = HashMap::new();
    watch_tree(&mut watches, &mut wd_to_dir, dir)?;
    let mut stream = inotify.into_event_stream(vec![0u8; 4096])?;
    let root = dir.to_path_buf();

    let (tx, rx) = mpsc::unbounded_channel();
    crate::task::spawn(async move {
        // Last-seen path hash (ADR-0047 decision 3); empty so every first event counts.
        let mut hashes: HashMap<PathBuf, u64> = HashMap::new();

        // Absolute deadline, not a relative sleep re-armed by irrelevant events, which could delay
        // the trigger forever under unrelated activity.
        let mut deadline = crate::debounce::Burst::default();
        // Armed when the root is deleted or renamed.
        let mut rewatch_at: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                event = stream.next() => {
                    match event {
                        Some(Ok(event)) => {
                            if event.mask.intersects(EventMask::IGNORED | EventMask::MOVE_SELF)
                                && wd_to_dir.get(&event.wd) == Some(&root)
                            {
                                // The root was deleted or renamed. Surviving watches cover a tree
                                // that is no longer the config (a symlinked subdirectory's target,
                                // the renamed root), no event can report the root's return, and
                                // every hashed path is about an inode that is gone.
                                // ponytail: a symlinked root repointed while its old target stays
                                // put reports nothing. Upgrade: watch the root's parent for its name.
                                rewatch_at = Some(lose_root(&mut watches, &mut wd_to_dir, &mut hashes));
                                continue;
                            }
                            if event.mask.contains(EventMask::IGNORED) {
                                // Kernel dropped this watch; remove it from `wd_to_dir`.
                                wd_to_dir.remove(&event.wd);
                                continue;
                            }

                            if event.mask.contains(EventMask::Q_OVERFLOW) {
                                // Events were lost, so any edit or new directory may have been missed.
                                hashes.clear();
                                // Fails only on the root itself: gone, its `IGNORED` maybe lost in
                                // the overflow, or out of watches. Retry as for a root reported gone.
                                if let Err(err) = watch_tree(&mut watches, &mut wd_to_dir, &root) {
                                    warn!("cannot re-watch {} after an inotify overflow: {err}; retrying", root.display());
                                    rewatch_at = Some(lose_root(&mut watches, &mut wd_to_dir, &mut hashes));
                                }
                                deadline.bump(debounce);
                                continue;
                            }

                            let Some(parent) = wd_to_dir.get(&event.wd) else {
                                continue; // watch already cleaned up above: ignore stragglers.
                            };
                            let Some(name) = event.name.as_deref() else {
                                continue; // event about the watched directory itself, not an entry.
                            };
                            let path = parent.join(name);

                            let arrived = event.mask.intersects(EventMask::CREATE | EventMask::MOVED_TO);
                            // A new link to a directory comes without `ISDIR`.
                            let linked = arrived && !event.mask.contains(EventMask::ISDIR) && path.is_dir();
                            let removed = event.mask.intersects(EventMask::DELETE | EventMask::MOVED_FROM);
                            // So does one that leaves.
                            let unlinked = removed
                                && !event.mask.contains(EventMask::ISDIR)
                                && wd_to_dir.values().any(|dir| dir.starts_with(&path));
                            if linked || unlinked || event.mask.contains(EventMask::ISDIR) {
                                if arrived {
                                    // Watch new dirs; `mkdir -p a/b/c` may be non-empty.
                                    // A link is walked from the root, as at startup: one back into the tree must
                                    // not rename the directories it leads to.
                                    let from = if linked { &root } else { &path };
                                    if let Err(err) = watch_tree(&mut watches, &mut wd_to_dir, from) {
                                        warn!("cannot watch {}: {err}; changes inside it will not reload", path.display());
                                    }
                                    // Nothing announces the files that came with it, or that were
                                    // written before its watch.
                                    if wd_to_dir.values().any(|dir| dir.starts_with(&path) && holds_config(dir)) {
                                        deadline.bump(debounce);
                                    }
                                } else if removed
                                    && (forget_subtree(&mut watches, &mut wd_to_dir, &mut hashes, &path) || unlinked)
                                {
                                    // The link may have led to a folder still in the tree, whose one
                                    // watch was filed under the link.
                                    if unlinked && let Err(err) = watch_tree(&mut watches, &mut wd_to_dir, &root) {
                                        warn!("cannot re-watch {}: {err}; changes inside it may not reload", root.display());
                                    }
                                    deadline.bump(debounce);
                                }
                                continue; // a directory itself is never a config file.
                            }

                            if !is_config(&path) {
                                continue; // not a config file: README, script, or editor swap.
                            }

                            if event.mask.intersects(EventMask::DELETE | EventMask::MOVED_FROM) {
                                // No bytes to hash; deletion always changes state.
                                hashes.remove(&path);
                                deadline.bump(debounce);
                                continue;
                            }

                            match hash_file(&path) {
                                Some(hash) if hashes.get(&path) == Some(&hash) => {} // unchanged.
                                Some(hash) => {
                                    hashes.insert(path, hash);
                                    deadline.bump(debounce);
                                }
                                None => {} // delete/move won the read race.
                            }
                        }
                        Some(Err(err)) => {
                            warn!("inotify read failed: {err}");
                        }
                        None => break, // the inotify fd closed: nothing left to watch.
                    }
                }
                _ = tokio::time::sleep_until(deadline.at().unwrap_or_else(tokio::time::Instant::now)), if deadline.at().is_some() => {
                    deadline = crate::debounce::Burst::default();
                    debug!("config changed; asking the Renderer to reload it");
                    if tx.send(()).is_err() {
                        break; // receiver dropped: nobody's listening any more.
                    }
                }
                _ = tokio::time::sleep_until(rewatch_at.unwrap_or_else(tokio::time::Instant::now)), if rewatch_at.is_some() => {
                    // ponytail: retries until the directory returns, one syscall a second. Ceiling:
                    // a config directory deleted for good retries forever. Upgrade: give up after a
                    // bounded number of tries and say so.
                    match watch_tree(&mut watches, &mut wd_to_dir, &root) {
                        Ok(()) => {
                            rewatch_at = None;
                            // Whatever happened while nothing was watching counts as a change.
                            deadline.bump(debounce);
                        }
                        Err(_) => rewatch_at = Some(tokio::time::Instant::now() + REWATCH_RETRY),
                    }
                }
            }
        }
    });

    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dotfiles-repository layout; `walk` explains why `metadata()`, not `file_type()`, follows it.
    #[tokio::test]
    async fn a_lua_file_inside_a_symlinked_subdirectory_still_fires_a_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("clock.lua"), "return {}").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("widgets")).unwrap();

        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();
        std::fs::write(outside.path().join("clock.lua"), "return { changed = true }").unwrap();

        assert!(
            recv_within(&mut rx, WAIT).await.is_some(),
            "an edit through a symlinked config subdirectory has to reload"
        );
    }

    async fn recv_within(rx: &mut mpsc::UnboundedReceiver<()>, timeout: Duration) -> Option<()> {
        tokio::time::timeout(timeout, rx.recv()).await.unwrap_or(None)
    }

    /// Rewrites `path` until a trigger arrives, riding out the delay before a new directory's watch exists.
    async fn write_until_triggered(rx: &mut mpsc::UnboundedReceiver<()>, path: &Path, contents: &str) -> bool {
        for _ in 0..20 {
            std::fs::write(path, contents).unwrap();
            if recv_within(rx, Duration::from_millis(100)).await.is_some() {
                return true;
            }
        }
        false
    }

    const SHORT_DEBOUNCE: Duration = Duration::from_millis(40);
    const WAIT: Duration = Duration::from_millis(500);

    #[tokio::test]
    async fn a_lua_or_frag_write_fires_a_trigger_wherever_it_lands() {
        // Any `.lua` matches, not just shell.lua; configs can split across files (ADR-0047).
        for (case, rel, seeded) in [
            ("a changed .frag", "background.frag", true),
            ("a non-shell .lua at the top level", "colors.lua", false),
            ("a .lua in a subdirectory present at startup", "widgets/clock.lua", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if seeded {
                std::fs::write(&path, "first").unwrap();
            }
            let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

            std::fs::write(&path, "second").unwrap();

            assert!(recv_within(&mut rx, WAIT).await.is_some(), "{case} must trigger a reload");
        }
    }

    #[tokio::test]
    async fn writing_an_unrelated_file_fires_no_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::fs::write(dir.path().join("notes.txt"), "not shell.lua").unwrap();

        assert!(recv_within(&mut rx, WAIT).await.is_none(), "an unrelated file must not trigger a reload");
    }

    #[tokio::test]
    async fn a_directory_created_after_startup_is_watched_for_lua_changes() {
        // A post-start `widgets/` folder must reload without restarting.
        let dir = tempfile::tempdir().unwrap();
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::fs::create_dir(dir.path().join("widgets")).unwrap();

        assert!(
            write_until_triggered(&mut rx, &dir.path().join("widgets/clock.lua"), "return {}").await,
            "a .lua file inside a directory created after startup must trigger a reload"
        );
    }

    /// inotify reports a new link to a directory as a plain file.
    #[tokio::test]
    async fn a_directory_linked_in_after_startup_is_watched_through_the_link() {
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::os::unix::fs::symlink(outside.path(), dir.path().join("m3")).unwrap();

        assert!(
            write_until_triggered(&mut rx, &outside.path().join("button.lua"), "return {}").await,
            "an edit in a library linked in after startup must trigger a reload"
        );
    }

    /// One watch covers a folder and a link to it, filed under whichever `read_dir` lists first.
    #[tokio::test]
    async fn removing_a_link_leaves_the_folder_it_led_to_watched() {
        let dir = tempfile::tempdir().unwrap();
        let widgets = dir.path().join("widgets");
        let link = |n: u32| std::os::unix::fs::symlink("widgets", dir.path().join(format!("link{n}"))).unwrap();
        let listed = || std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().path());
        // The order is the filesystem's own, so links are added until it lists one of them first.
        link(0);
        std::fs::create_dir(&widgets).unwrap();
        let first = (1..1000).find_map(|n| {
            link(n);
            listed().next().filter(|first| *first != widgets)
        });
        let first = first.expect("a link listed before the folder");
        listed().filter(|path| *path != first && *path != widgets).for_each(|path| std::fs::remove_file(path).unwrap());
        assert_eq!(listed().collect::<Vec<_>>(), [first.clone(), widgets.clone()]);
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::fs::remove_file(first).unwrap();
        let _ = recv_within(&mut rx, WAIT).await;

        assert!(
            write_until_triggered(&mut rx, &widgets.join("clock.lua"), "return {}").await,
            "an edit in the real folder must still trigger a reload"
        );
    }

    #[tokio::test]
    async fn removing_a_link_to_an_outside_directory_fires_a_trigger_and_stops_watching_it() {
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let link = dir.path().join("m3");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::fs::remove_file(&link).unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_some(), "its modules left the config");

        std::fs::write(outside.path().join("button.lua"), "return {}").unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_none(), "it is no longer part of the config");
    }

    /// One `MOVED_TO` announces the directory and nothing announces its files.
    #[tokio::test]
    async fn a_directory_moved_in_fires_only_when_it_holds_config_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        for made in ["config", "empty", "widgets/deep"] {
            std::fs::create_dir_all(dir.path().join(made)).unwrap();
        }
        std::fs::write(dir.path().join("widgets/deep/clock.lua"), "return {}").unwrap();
        let mut rx = spawn_watcher(&config, SHORT_DEBOUNCE).unwrap();

        std::fs::rename(dir.path().join("empty"), config.join("empty")).unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_none(), "nothing in it can change the config");
        std::fs::rename(dir.path().join("widgets"), config.join("widgets")).unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_some(), "the modules in it are new to the config");
    }

    #[tokio::test]
    async fn rewriting_a_lua_file_fires_only_when_its_contents_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell.lua");
        let mut rx = spawn_watcher(dir.path(), SHORT_DEBOUNCE).unwrap();

        std::fs::write(&path, "return {}").unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_some(), "the first write must fire a trigger");
        assert!(recv_within(&mut rx, SHORT_DEBOUNCE * 3).await.is_none(), "must settle before the next write");

        // Write-truncate-rewrite with identical bytes emits CLOSE_WRITE but is no change.
        std::fs::write(&path, "return {}").unwrap();
        assert!(
            recv_within(&mut rx, WAIT).await.is_none(),
            "rewriting identical contents must not fire a second trigger"
        );

        std::fs::write(&path, "return { id = 2 }").unwrap();
        assert!(recv_within(&mut rx, WAIT).await.is_some(), "a genuinely changed rewrite must still fire a trigger");
    }
}
