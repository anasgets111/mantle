//! [`StorageController`] owns JSON files declared with `persistent_table`, keyed by absolute path
//! (ADR-0136).

pub use shared::state::storage::StorageState;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use inotify::{EventMask, Inotify, WatchMask, Watches};
use serde_json::{Map, Value};
use shared::{debug, info, warn};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::debounce::Burst;

/// Delay after the last write before rewriting. Scroll offsets and search drafts can call `:set()`
/// per keystroke; each otherwise serializes, writes, and renames.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(1000);

/// Each file's pending save and when it fires.
type Saves = HashMap<PathBuf, (Burst, JoinHandle<()>)>;

/// Behind one lock, so a sync sees memory and the last disk copy together.
#[derive(Default)]
struct Stores {
    stores: HashMap<String, Store>,
    watches: Option<Watches>,
}

#[derive(Default)]
struct Store {
    values: Map<String, Value>,
    defaults: Value,
    /// The file as this shell last read or wrote it; any other content is someone else's write.
    on_disk: Option<Map<String, Value>>,
    /// The file its path leads to; a symlink's writes are reported under that name.
    target: Option<PathBuf>,
    /// The parse error last logged, so a file left broken logs once.
    error: Option<String>,
    /// `Some` while the first read is in flight: the writes made meanwhile, `null` deleting, to
    /// replay over the file's contents. The store publishes nothing until then.
    pending: Option<Map<String, Value>>,
    /// A watch event arrived while `pending`, so the first read may predate the file.
    stale: bool,
}

#[derive(Clone)]
pub struct StorageController {
    stores: Arc<Mutex<Stores>>,
    /// One pending save per file, replaced by its next write. Files debounce independently; one
    /// file written every second cannot starve another's save.
    saves: Arc<Mutex<Saves>>,
    signal_tx: UnboundedSender<()>,
}

impl StorageController {
    /// Watches declared files for other writers, other shells included (ADR-0223).
    pub fn new(signal_tx: UnboundedSender<()>) -> Self {
        let stores = Arc::new(Mutex::new(Stores::default()));
        match Inotify::init().and_then(|inotify| Ok((inotify.watches(), inotify.into_event_stream(vec![0u8; 4096])?))) {
            Ok((watches, mut events)) => {
                stores.lock().expect("storage state mutex poisoned").watches = Some(watches);
                let (stores, signal_tx) = (Arc::clone(&stores), signal_tx.clone());
                crate::task::spawn(async move {
                    while let Some(event) = events.next().await {
                        let event = match event {
                            Ok(event) => event,
                            Err(err) => {
                                warn!("reading the store watch failed: {err}");
                                // A failure that repeats must not spin.
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                        };
                        let guard = stores.lock().expect("storage state mutex poisoned");
                        // A nameless event is a queue overflow, which may have hidden any store's write.
                        let named = guard
                            .stores
                            .iter()
                            .map(|(key, store)| (PathBuf::from(key), store))
                            .filter(|(path, store)| {
                                event.name.is_none()
                                    || path.file_name() == event.name.as_deref()
                                    || store.target.as_deref().and_then(Path::file_name) == event.name.as_deref()
                            })
                            .map(|(path, _)| path);
                        for path in named {
                            let (stores, signal_tx) = (Arc::clone(&stores), signal_tx.clone());
                            // A new file is still empty; its `CLOSE_WRITE` follows. A new link has none.
                            let created = event.mask.contains(EventMask::CREATE);
                            tokio::task::spawn_blocking(move || {
                                if !created || relinked(&stores, &path) {
                                    sync(&stores, &path, false, &signal_tx);
                                }
                            });
                        }
                    }
                });
            }
            Err(err) => warn!("cannot watch stores, so other writers go unseen: {err}"),
        }
        Self { stores, saves: Arc::default(), signal_tx }
    }

    pub fn snapshot(&self) -> StorageState {
        let guard = self.stores.lock().expect("storage state mutex poisoned");
        StorageState {
            contents: guard
                .stores
                .iter()
                .filter(|(_, store)| store.pending.is_none())
                .map(|(key, store)| (key.clone(), store.values.clone().into()))
                .collect(),
        }
    }

    /// `persistent_table { path, defaults }`, re-sent each evaluation (ADR-0136 decision 1).
    /// The first declaration reads the file off the Supervisor loop (see [`Self::land`]); later
    /// ones use the newer in-memory copy.
    ///
    /// `defaults` fills missing keys without overwriting stored ones, so adding a default is a new
    /// key, not a reset. A changed merge schedules a save, creating the file on first run.
    pub fn open(&self, path: &str, defaults: &Value) {
        let path = PathBuf::from(path);
        let key = path.to_string_lossy().into_owned();

        let changed = {
            let mut guard = self.stores.lock().expect("storage state mutex poisoned");
            let Some(store) = guard.stores.get_mut(&key) else {
                let store = Store { defaults: defaults.clone(), pending: Some(Map::new()), ..Store::default() };
                guard.stores.insert(key, store);
                let this = self.clone();
                tokio::task::spawn_blocking(move || this.land(&path));
                return;
            };
            store.defaults = defaults.clone();
            // A store still loading merges the latest defaults when it lands.
            store.pending.is_none() && fill_missing(&mut store.values, defaults)
        };

        if changed {
            self.schedule_save(path);
            let _ = self.signal_tx.send(());
        }
    }

    /// The first read of `path`: the file, then its defaults, then the writes made while it read,
    /// so a write wins over the file. Reads again while a watch event flags it stale. Pushes once,
    /// even for a broken file.
    fn land(&self, path: &Path) {
        let changed = loop {
            watch(&self.stores, path, true);
            let disk = load(path);
            let mut guard = self.stores.lock().expect("storage state mutex poisoned");
            let Some(store) = guard.stores.get_mut(&*path.to_string_lossy()) else { return };
            // ponytail: re-reads while events keep coming, so a file rewritten faster than it reads
            // never lands. Upgrade: cap the retries, then land and run one `sync`.
            if std::mem::take(&mut store.stale) {
                continue;
            }
            let writes = store.pending.take().unwrap_or_default();
            store.on_disk = disk.unwrap_or_else(|err| {
                log_parse_error(store, path, err);
                None
            });
            store.values = store.on_disk.clone().unwrap_or_default();
            let filled = fill_missing(&mut store.values, &store.defaults);
            let written = !writes.is_empty();
            for (key, value) in writes {
                write(&mut store.values, &key, value);
            }
            // Under the lock, so the push is queued by the time a snapshot shows the store.
            let _ = self.signal_tx.send(());
            break filled || written;
        };
        if changed {
            // `tokio::spawn` from a blocking thread: `spawn_blocking` runs it inside the runtime.
            self.schedule_save(path.to_path_buf());
        }
    }

    /// `store:set(key, value)` (ADR-0136 decision 2): stores one key, pushes immediately for the
    /// next resolve, and saves after writes stop.
    ///
    /// JSON `null` deletes the key; this is how Lua `nil` arrives.
    ///
    /// A write that changes nothing publishes nothing, sparing a whole-store snapshot and the
    /// renderer it would dirty; configs need no equality guard of their own around each write.
    ///
    /// The save stays unconditional: rewriting is the only repair for a deleted file.
    ///
    /// While the first read is in flight, the write is held, then pushed and saved when it lands.
    pub fn set(&self, path: &str, key: &str, value: Value) {
        let path = PathBuf::from(path);
        if key.is_empty() {
            debug!("refused a write to {}; a key cannot be empty", path.display());
            return;
        }

        let changed = {
            let mut guard = self.stores.lock().expect("storage state mutex poisoned");
            let Some(store) = guard.stores.get_mut(&*path.to_string_lossy()) else {
                debug!("refused a write to {}; no persistent_table declared it", path.display());
                return;
            };
            if let Some(writes) = &mut store.pending {
                writes.insert(key.to_string(), value);
                return;
            }
            write(&mut store.values, key, value)
        };

        if changed {
            debug!(2; "store value changed: {}:{}", path.display(), key);
        }
        self.schedule_save(path);
        if changed {
            let _ = self.signal_tx.send(());
        }
    }

    /// Replaces this file's pending save with one [`SAVE_DEBOUNCE`] away; [`Self::flush`] writes it at exit.
    fn schedule_save(&self, path: PathBuf) {
        let (stores, signal_tx, target) = (Arc::clone(&self.stores), self.signal_tx.clone(), path.clone());
        let mut saves = self.saves.lock().expect("storage saves mutex poisoned");
        // A steady writer is saved every `MAX_WAIT`, not never. A save already running keeps running.
        let mut burst = match saves.remove(&path) {
            Some((burst, save)) if burst.at().is_some_and(|at| at > tokio::time::Instant::now()) => {
                save.abort();
                burst
            }
            _ => Burst::default(),
        };
        burst.bump(SAVE_DEBOUNCE);
        let at = burst.at().expect("bumped above");
        let handle = crate::task::spawn(async move {
            tokio::time::sleep_until(at).await;
            // Off the Supervisor loop: a read, directory creation, write, and rename, potentially on
            // a spun-down disk or NFS mount.
            let _ = tokio::task::spawn_blocking(move || sync(&stores, &target, true, &signal_tx)).await;
        });
        saves.insert(path, (burst, handle));
    }

    /// Writes every save still waiting, for shutdown.
    pub async fn flush(&self) {
        let waiting = std::mem::take(&mut *self.saves.lock().expect("storage saves mutex poisoned"));
        for (path, (_, save)) in waiting {
            if save.is_finished() {
                continue;
            }
            save.abort();
            let (stores, signal_tx) = (Arc::clone(&self.stores), self.signal_tx.clone());
            let _ = tokio::task::spawn_blocking(move || sync(&stores, &path, true, &signal_tx)).await;
        }
    }
}

/// Takes `path`'s disk copy whole when someone else changed it, dropping unsaved writes, pushes a
/// difference, and writes when `save` asks or a just-fixed file lacks defaults (ADR-0223).
fn sync(stores: &Mutex<Stores>, path: &Path, save: bool, signal_tx: &UnboundedSender<()>) {
    // Read to rename in turn, so a watch and a save cannot land out of order.
    static SERIAL: Mutex<()> = Mutex::new(());
    let _serial = SERIAL.lock().expect("storage sync mutex poisoned");
    let key = path.to_string_lossy();
    // Before the read: a read made while the first one is in flight could otherwise reach the lock
    // after it lands and replace the writes it replayed.
    {
        let mut guard = stores.lock().expect("storage state mutex poisoned");
        let Some(store) = guard.stores.get_mut(&*key) else { return };
        if store.pending.is_some() {
            // Its first read may have missed this write; it reads again before landing.
            store.stale = true;
            return;
        }
    }
    // Before the read, so an edit after it is an event, also where a link leads by now.
    watch(stores, path, false);
    let disk = load(path);
    let contents = {
        let mut guard = stores.lock().expect("storage state mutex poisoned");
        // Loaded above, and a store never goes back to loading.
        let Some(store) = guard.stores.get_mut(&*key) else { return };
        let disk = match disk {
            Ok(disk) => disk,
            Err(err) => return log_parse_error(store, path, err),
        };
        let fixed = store.error.take().is_some();
        if fixed {
            info!("{} is readable again", path.display());
        }
        let present = disk.is_some();
        if let Some(disk) = disk.filter(|disk| store.on_disk.as_ref() != Some(disk)) {
            let mut values = disk.clone();
            fill_missing(&mut values, &store.defaults);
            store.on_disk = Some(disk);
            if store.values != values {
                store.values = values;
                let _ = signal_tx.send(());
            }
        }
        // A steady writer repeating one value must not rewrite the file; a deleted one is still restored.
        let current = present && Some(&store.values) == store.on_disk.as_ref();
        if current || !(save || fixed) {
            return;
        }
        store.values.clone()
    };
    watch(stores, path, true);
    let saved = serde_json::to_vec_pretty(&contents).map_err(std::io::Error::other).and_then(|mut json| {
        json.push(b'\n');
        shared::write_atomic(path, &json)
    });
    if let Err(err) = saved {
        return warn!("could not save {}: {err}", path.display());
    }
    if let Some(store) = stores.lock().expect("storage state mutex poisoned").stores.get_mut(&*key) {
        store.on_disk = Some(contents);
    }
}

/// Whether `path` is a symlink that leads elsewhere than when it was last watched.
fn relinked(stores: &Mutex<Stores>, path: &Path) -> bool {
    let target = path.is_symlink().then(|| std::fs::canonicalize(path).ok()).flatten();
    let guard = stores.lock().expect("storage state mutex poisoned");
    target.is_some() && guard.stores.get(&*path.to_string_lossy()).is_some_and(|store| store.target != target)
}

/// Watches `path`'s directory for writes that land on a name, again at each sync in case it was recreated
/// or a link was pointed elsewhere. Our temporary's name never matches a declared file. A symlink's writes
/// land in its target's directory, so that is watched too. Only a first read or a save may `create` a
/// missing directory: an event must not undo its removal.
fn watch(stores: &Mutex<Stores>, path: &Path, create: bool) {
    let target = std::fs::canonicalize(path).ok();
    let mut watches = {
        let mut guard = stores.lock().expect("storage state mutex poisoned");
        if let Some(store) = guard.stores.get_mut(&*path.to_string_lossy()) {
            store.target.clone_from(&target);
        }
        guard.watches.clone()
    };
    let mask = WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::CREATE;
    for dir in [Some(path), target.as_deref()].into_iter().flatten().filter_map(Path::parent) {
        let made = if create { std::fs::create_dir_all(dir) } else { Ok(()) };
        let watched = made.and_then(|()| watches.as_mut().map_or(Ok(()), |w| w.add(dir, mask).map(drop)));
        if let Err(err) = watched
            && (create || err.kind() != std::io::ErrorKind::NotFound)
        {
            warn!("cannot watch {}: {err}", dir.display());
        }
    }
}

fn log_parse_error(store: &mut Store, path: &Path, err: String) {
    if store.error.as_ref() != Some(&err) {
        warn!("{} keeps its last values and is not saved over until it parses: {err}", path.display());
        store.error = Some(err);
    }
}

/// `None` when missing, normal on first run; an error for anything a save would destroy.
fn load(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match std::fs::read_to_string(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
        Ok(contents) => match serde_json::from_str(&contents).map_err(|err| err.to_string())? {
            Value::Object(map) => Ok(Some(map)),
            _ => Err("not a JSON object".to_string()),
        },
    }
}

/// Stores one key, `null` deleting it, and reports whether it changed.
fn write(values: &mut Map<String, Value>, key: &str, value: Value) -> bool {
    match value {
        Value::Null => values.remove(key).is_some(),
        value if values.get(key) == Some(&value) => false,
        value => {
            values.insert(key.to_string(), value);
            true
        }
    }
}

/// Copies missing top-level keys from `defaults` into `stored` and reports whether it changed.
/// Values, including tables, replace as one key; nested tables do not merge.
fn fill_missing(stored: &mut Map<String, Value>, defaults: &Value) -> bool {
    let Some(defaults) = defaults.as_object() else { return false };
    let mut changed = false;
    for (key, value) in defaults {
        if !stored.contains_key(key) {
            stored.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::{dispatcher, poll_until, within};
    use serde_json::json;
    use std::os::unix::fs::OpenOptionsExt;

    fn controller() -> (StorageController, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (StorageController::new(tx), rx)
    }

    /// `open`, then waits for the first read to land.
    async fn opened(controller: &StorageController, path: &str, defaults: Value) {
        controller.open(path, &defaults);
        poll_until(|| controller.snapshot().contents.contains_key(path).then_some(())).await;
    }

    #[test]
    fn only_a_missing_file_loads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(&dir.path().join("missing.json")), Ok(None));
        let unreadable = dir.path().join("binary.json");
        std::fs::write(&unreadable, [0xff, 0xfe]).unwrap();
        assert!(load(&unreadable).is_err(), "a file a save would destroy is an error, not a first run");
    }

    #[tokio::test]
    async fn defaults_fill_a_new_file_and_a_stored_key_wins_over_a_default() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.json").to_string_lossy().into_owned();
        let stored = dir.path().join("stored.json");
        std::fs::write(&stored, r#"{ "theme": "latte" }"#).unwrap();
        let stored = stored.to_string_lossy().into_owned();
        let (controller, _rx) = controller();

        opened(&controller, &fresh, json!({ "theme": "mocha", "dnd": false })).await;
        // Reload: an author adds a default after the config already ran.
        opened(&controller, &stored, json!({ "theme": "mocha", "dnd": true })).await;

        assert_eq!(controller.snapshot().contents[&fresh], json!({ "theme": "mocha", "dnd": false }));
        assert_eq!(controller.snapshot().contents[&stored], json!({ "theme": "latte", "dnd": true }));
    }

    #[tokio::test]
    async fn a_reopen_does_not_re_read_the_file_under_a_live_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json").to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({ "theme": "mocha" })).await;

        controller.set(&path, "theme", json!("latte"));
        controller.open(&path, &json!({ "theme": "mocha" }));

        assert_eq!(
            controller.snapshot().contents[&path]["theme"],
            json!("latte"),
            "the in-memory copy is newer than the disk one by the time an evaluation re-declares it"
        );
    }

    /// Reads the saved file once the `spawn_blocking` save has landed. Paused time does not wait for
    /// blocking tasks, so this polls on the real clock; `yield_now` keeps the runtime busy so the
    /// paused clock cannot jump past the deadline.
    async fn saved(file: &Path) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(file) {
                return text;
            }
            assert!(std::time::Instant::now() < deadline, "{} was never saved", file.display());
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn dispatch_routes_open_and_set_and_drops_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json").to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        let dispatch = dispatcher(shared::Capability::Storage, super::super::dispatch, &controller);

        let defaults = || json!({ "theme": "mocha" });
        dispatch("open", vec!["relative.json".into(), defaults()]);
        dispatch("nonsense", vec![path.clone().into(), defaults()]);
        assert!(controller.snapshot().contents.is_empty());

        dispatch("open", vec![path.clone().into(), defaults()]);
        assert_eq!(poll_until(|| controller.snapshot().contents.get(&path).cloned()).await, defaults());
        dispatch("set", vec![path.clone().into(), 7.into(), "latte".into()]);
        dispatch("set", vec![path.clone().into(), "theme".into(), "latte".into()]);
        dispatch("set", vec![path.clone().into(), "dnd".into(), true.into()]);
        assert_eq!(controller.snapshot().contents[&path], json!({ "theme": "latte", "dnd": true }));
        dispatch("set", vec![path.clone().into(), "dnd".into(), serde_json::Value::Null]);
        assert_eq!(controller.snapshot().contents[&path], json!({ "theme": "latte" }), "a nil value deletes the key");
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_write_of_a_burst_is_the_one_that_reaches_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join("state.json");
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;

        for value in 1..=5 {
            controller.set(&path, "scroll", json!(value));
        }
        assert!(!file.exists(), "nothing is written while the writes are still coming");

        tokio::time::sleep(SAVE_DEBOUNCE * 2).await;

        let written: serde_json::Value = serde_json::from_str(&saved(&file).await).unwrap();
        assert_eq!(written, json!({ "scroll": 5 }));
        let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "state.json")
            .collect();
        assert!(leftovers.is_empty(), "the rename is the write; nothing else may survive it: {leftovers:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_shell_writing_after_the_first_saved_keeps_both_keys() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        let ((first, mut a), (second, mut b)) = (controller(), controller());
        opened(&first, &path, json!({})).await;
        opened(&second, &path, json!({})).await;
        while b.try_recv().is_ok() {}

        first.set(&path, "wallpaper", json!("/w/1.jpg"));
        within(b.recv()).await.unwrap();
        while a.try_recv().is_ok() {}
        second.set(&path, "theme", json!("latte"));
        within(a.recv()).await.unwrap(); // the first shell saw the second's save land

        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written, json!({ "wallpaper": "/w/1.jpg", "theme": "latte" }));
    }

    #[tokio::test]
    async fn an_external_write_is_pushed_whether_renamed_or_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        std::fs::write(&file, r#"{"theme":"mocha"}"#).unwrap();
        let (controller, mut rx) = controller();
        opened(&controller, &path, json!({ "dnd": false })).await;
        within(rx.recv()).await.unwrap();

        let renamed = dir.path().join("sedXYZ");
        std::fs::write(&renamed, r#"{"theme":"latte"}"#).unwrap();
        std::fs::rename(&renamed, &file).unwrap();
        within(rx.recv()).await.unwrap();
        assert_eq!(controller.snapshot().contents[&path], json!({ "theme": "latte", "dnd": false }), "defaults stay");

        std::fs::write(&file, r#"{"theme":"frappe"}"#).unwrap();
        within(rx.recv()).await.unwrap();
        assert_eq!(controller.snapshot().contents[&path]["theme"], json!("frappe"));
    }

    #[tokio::test]
    async fn an_external_write_to_a_symlinks_target_is_pushed() {
        let (dir, dotfiles) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (link, target) = (dir.path().join("state.json"), dotfiles.path().join("real.json"));
        std::fs::write(&target, r#"{"theme":"mocha"}"#).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let path = link.to_string_lossy().into_owned();
        let (controller, mut rx) = controller();
        opened(&controller, &path, json!({})).await;
        within(rx.recv()).await.unwrap();

        std::fs::write(&target, r#"{"theme":"latte"}"#).unwrap();
        within(rx.recv()).await.unwrap();
        assert_eq!(controller.snapshot().contents[&path]["theme"], json!("latte"));
        shared::write_atomic(&link, br#"{"theme":"frappe"}"#).unwrap();
        within(rx.recv()).await.unwrap();
        assert_eq!(controller.snapshot().contents[&path]["theme"], json!("frappe"), "another shell's save");
    }

    /// A store at `state.json`, first a link or a plain file, that `relink` turns into a link to its second
    /// argument while the shell runs: the new target's edits show and the next set is saved there.
    async fn follows_a_new_link(linked: bool, relink: fn(&Path, &Path)) {
        let (dir, dotfiles) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (file, old, new) =
            (dir.path().join("state.json"), dir.path().join("old.json"), dotfiles.path().join("new.json"));
        std::fs::write(if linked { &old } else { &file }, r#"{"theme":"mocha"}"#).unwrap();
        if linked {
            std::os::unix::fs::symlink(&old, &file).unwrap();
        }
        std::fs::write(&new, r#"{"theme":"latte"}"#).unwrap();
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;

        let shows = async |theme: &str| {
            poll_until(|| (controller.snapshot().contents[&path]["theme"] == json!(theme)).then_some(())).await;
        };
        relink(&file, &new);
        shows("latte").await;
        std::fs::write(&new, r#"{"theme":"frappe"}"#).unwrap();
        shows("frappe").await;
        controller.set(&path, "dnd", json!(true));
        controller.flush().await;
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&new).unwrap()).unwrap();
        assert_eq!(saved, json!({ "theme": "frappe", "dnd": true }));
    }

    #[tokio::test]
    async fn a_link_pointed_at_another_file_is_followed() {
        follows_a_new_link(true, |file, new| {
            let swap = file.with_extension("swap");
            std::os::unix::fs::symlink(new, &swap).unwrap();
            std::fs::rename(&swap, file).unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_plain_file_replaced_by_a_link_is_followed() {
        follows_a_new_link(false, |file, new| {
            std::fs::remove_file(file).unwrap();
            std::os::unix::fs::symlink(new, file).unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_removed_directory_stays_removed_until_the_next_save() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shell");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("state.json");
        std::fs::write(&file, r#"{"theme":"mocha"}"#).unwrap();
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;

        std::fs::remove_dir_all(&dir).unwrap();
        // The event's sync finds the file gone; one more waits for it to end.
        poll_until(|| controller.stores.lock().unwrap().stores[&path].target.is_none().then_some(())).await;
        sync(&controller.stores, &file, false, &controller.signal_tx);
        assert!(!dir.exists());

        controller.set(&path, "theme", json!("latte"));
        controller.flush().await;
        assert!(std::fs::read_to_string(&file).unwrap().contains("latte"));
        std::fs::write(&file, r#"{"theme":"frappe"}"#).unwrap();
        poll_until(|| (controller.snapshot().contents[&path]["theme"] == json!("frappe")).then_some(())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_fixed_malformed_file_wins_whole_over_writes_made_while_it_was_broken() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        std::fs::write(&file, "{oops").unwrap();
        let path = file.to_string_lossy().into_owned();
        let (controller, mut rx) = controller();
        opened(&controller, &path, json!({})).await;
        controller.set(&path, "theme", json!("latte"));
        tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(150)).await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops", "a hand edit gone wrong is the owner's to fix");
        while rx.try_recv().is_ok() {}

        let fixed = r#"{"wallpaper":"/w/1.jpg"}"#;
        std::fs::write(&file, fixed).unwrap();
        within(rx.recv()).await.unwrap();
        assert_eq!(controller.snapshot().contents[&path], json!({ "wallpaper": "/w/1.jpg" }), "the newer edit wins");
        tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(150)).await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), fixed, "nothing rewrites a file the shell agrees with");
    }

    /// A FIFO at a store's path, which holds its first read open until the test writes it. On an
    /// unwind it puts a regular file at the path and opens the FIFO for writing, so a read held
    /// there, or starting soon, sees end of file and the runtime can shut down instead of hanging.
    struct Fifo {
        path: PathBuf,
        link: PathBuf,
    }

    impl Fifo {
        fn new(path: &Path) -> Self {
            nix::unistd::mkfifo(path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
            // The test renames a regular file over the path, so release the FIFO through a second name.
            let link = path.with_extension("fifo");
            std::fs::hard_link(path, &link).unwrap();
            Self { path: path.to_path_buf(), link }
        }
    }

    impl Drop for Fifo {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                return;
            }
            let swap = self.link.with_extension("swap");
            let _ = std::fs::write(&swap, "{}").and_then(|()| std::fs::rename(&swap, &self.path));
            // Opening for writing fails until a reader has the FIFO open; the read may not have begun.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let open = || std::fs::File::options().write(true).custom_flags(libc::O_NONBLOCK).open(&self.link);
            while open().is_err() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// A FIFO with no writer holds the first read open until the test writes the file. Real time:
    /// a paused clock stops while that read blocks, so a poll waiting for it would never wake.
    #[tokio::test]
    async fn a_first_read_blocks_no_other_store_and_writes_made_while_it_reads_win() {
        let dir = tempfile::tempdir().unwrap();
        let (file, other) = (dir.path().join("slow.json"), dir.path().join("other.json"));
        let (path, other) = (file.to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
        let _fifo = Fifo::new(&file);
        let (controller, mut rx) = controller();
        let dispatch = dispatcher(shared::Capability::Storage, super::super::dispatch, &controller);
        opened(&controller, &other, json!({})).await;

        dispatch("open", vec![path.clone().into(), json!({ "dnd": true })]);
        // The write end opens once the read has opened the read end, so the read has begun.
        let open = || std::fs::File::options().write(true).custom_flags(libc::O_NONBLOCK).open(&file).ok();
        let mut writer = poll_until(open).await;
        while rx.try_recv().is_ok() {}
        dispatch("set", vec![other.clone().into(), "theme".into(), "latte".into()]);
        assert!(rx.try_recv().is_ok(), "a loaded store still writes and pushes");
        assert_eq!(controller.snapshot().contents[&other], json!({ "theme": "latte" }));
        dispatch("set", vec![path.clone().into(), "theme".into(), "latte".into()]);
        dispatch("set", vec![path.clone().into(), "gone".into(), serde_json::Value::Null]);
        dispatch("open", vec![path.clone().into(), json!({ "theme": "frappe" })]);
        assert!(rx.try_recv().is_err(), "a loading store publishes nothing");
        assert!(!controller.snapshot().contents.contains_key(&path));

        let disk = r#"{"theme":"mocha","gone":1,"kept":2}"#;
        // A regular file at the path first, so no later read waits on the FIFO.
        std::fs::write(dir.path().join("swap"), disk).unwrap();
        std::fs::rename(dir.path().join("swap"), &file).unwrap();
        std::io::Write::write_all(&mut writer, disk.as_bytes()).unwrap();
        drop(writer);
        let landed = poll_until(|| controller.snapshot().contents.get(&path).cloned()).await;

        let merged = json!({ "theme": "latte", "kept": 2 });
        assert_eq!(landed, merged, "the writes win, and the latest defaults fill");
        assert!(rx.try_recv().is_ok());
        let written = || serde_json::from_str::<Value>(&std::fs::read_to_string(&file).ok()?).ok();
        poll_until(|| written().filter(|written| *written == merged)).await;
    }

    #[tokio::test]
    async fn a_write_just_before_exit_reaches_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;
        controller.set(&path, "theme", json!("latte"));
        controller.flush().await;
        assert!(std::fs::read_to_string(&file).unwrap().contains("latte"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_that_never_stops_changing_reaches_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;
        for n in 0..60 {
            controller.set(&path, "elapsed", json!(n));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The paused clock stays inside the last write's delay here, so only the longest wait saves.
        saved(&file).await;
    }

    #[tokio::test]
    async fn our_own_save_never_passes_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;
        // Without `float_roundtrip`, `serde_json` reads this float back one bit off.
        controller.set(&path, "elapsed", json!(133.61615821644043));
        controller.flush().await;
        controller.set(&path, "theme", json!("latte"));
        sync(&controller.stores, &file, false, &controller.signal_tx);
        assert_eq!(controller.snapshot().contents[&path]["theme"], json!("latte"));
    }

    #[tokio::test]
    async fn a_save_with_nothing_new_leaves_the_file_alone_but_restores_a_deleted_one() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        let path = file.to_string_lossy().into_owned();
        let (controller, _rx) = controller();
        opened(&controller, &path, json!({})).await;
        controller.set(&path, "theme", json!("latte"));
        controller.flush().await;
        // Held open, so a replacement cannot reuse its inode number.
        let first = std::fs::File::open(&file).unwrap();
        controller.set(&path, "theme", json!("latte"));
        controller.flush().await;
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), first.metadata().unwrap().ino());

        std::fs::remove_file(&file).unwrap();
        controller.set(&path, "theme", json!("latte"));
        controller.flush().await;
        assert!(file.exists());
    }
}
