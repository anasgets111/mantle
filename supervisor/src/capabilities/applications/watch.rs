//! Rescans `mantle.applications` when an applications directory changes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use inotify::{EventMask, Inotify, WatchMask};
use shared::warn;

use super::scan::walk;

/// Rescan 250 ms after the last event: one package install writes a burst of entries.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Returns once `events` is quiet for [`DEBOUNCE`], or [`crate::debounce::MAX_WAIT`] after the first.
async fn settle<S: futures_util::Stream + Unpin>(mut events: S) {
    let mut burst = crate::debounce::Burst::default();
    burst.bump(DEBOUNCE);
    while let Some(at) = burst.at()
        && let Ok(Some(_)) = tokio::time::timeout_at(at, events.next()).await
    {
        burst.bump(DEBOUNCE);
    }
}

/// Watches `dirs`, scans, and repeats after each settled burst of changes, until aborted.
///
/// Watching comes before scanning, so a change made during the scan triggers another. A failed
/// watch still scans once and leaves `refresh` as the only rescan.
///
/// ponytail: every burst rescans every directory and rebuilds every watch, so new subdirectories
/// and directories created after startup need no bookkeeping. Ceiling: a few hundred entries per
/// burst; the upgrade is rescanning and rewatching only the changed directory.
pub(super) async fn run(dirs: Arc<[PathBuf]>, rescan: Arc<dyn Fn() + Send + Sync>) {
    loop {
        let (dirs, rescan) = (Arc::clone(&dirs), Arc::clone(&rescan));
        let Ok(watched) = tokio::task::spawn_blocking(move || {
            let watched = watch(&dirs);
            rescan();
            watched
        })
        .await
        else {
            return; // the scan panicked; its mutex is poisoned and `refresh` panics the same way.
        };
        let mut stream = match watched.and_then(events) {
            Ok(stream) => stream,
            Err(err) => {
                warn!("cannot watch the applications directories: {err}; only `refresh` rescans them");
                return;
            }
        };
        if stream.next().await.is_none() {
            return;
        }
        settle(&mut stream).await;
    }
}

/// Events that can change the app list: `.desktop` files, directories, extensionless names (a
/// symlink to a directory arrives without `ISDIR`) and the watch itself. `mimeinfo.cache` and other
/// caches are rewritten by the packages that trigger a scan anyway.
///
/// ponytail: a symlink to a directory named with an extension is missed until the next event.
fn events(
    inotify: Inotify,
) -> std::io::Result<impl Stream<Item = std::io::Result<inotify::Event<std::ffi::OsString>>> + Unpin> {
    Ok(inotify.into_event_stream(vec![0u8; 4096])?.filter(|event| {
        std::future::ready(event.as_ref().map_or(true, |event| {
            event.mask.contains(EventMask::ISDIR)
                || event
                    .name
                    .as_ref()
                    .is_none_or(|name| std::path::Path::new(name).extension().is_none_or(|ext| ext == "desktop"))
        }))
    }))
}

/// One inotify instance over every directory the scan walks. A missing directory is watched
/// through its nearest existing ancestor, whose `CREATE` announces it.
fn watch(dirs: &[PathBuf]) -> std::io::Result<Inotify> {
    let inotify = Inotify::init()?;
    let changes = crate::capabilities::folders::controller::watch_mask();
    let add = |path: &std::path::Path, mask| match inotify.watches().add(path, mask) {
        // Removed since the walk: the scan that follows sees it gone.
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    };
    for dir in dirs {
        // A directory created between the walk and the ancestor's watch sent no event, so walk again
        // until the nearest ancestor is the one watched. At most one round per level of the path.
        let mut watched = None;
        for _ in dir.ancestors() {
            let mut walked = Vec::new();
            walk(dir, 0, &mut walked, &mut Vec::new());
            for path in &walked {
                add(path, changes)?;
            }
            let ancestor = walked.is_empty().then(|| dir.ancestors().skip(1).find(|path| path.is_dir())).flatten();
            let Some(ancestor) = ancestor.filter(|ancestor| watched != Some(*ancestor)) else { break };
            add(ancestor, WatchMask::CREATE | WatchMask::MOVED_TO)?;
            watched = Some(ancestor);
        }
    }
    Ok(inotify)
}
