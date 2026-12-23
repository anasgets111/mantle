//! The file `keep` writes.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use shared::state::outputs::OutputSettings;

use super::model::Change;

/// Settings by [`Head::id`](super::model::Head::id).
pub type Kept = BTreeMap<String, OutputSettings>;

/// Far above any set of monitors.
const LARGEST: u64 = 1 << 20;

/// Follows a link, as `persistent_table` does: people link their dotfiles. Never waits on a FIFO.
fn open(path: &Path, options: &mut OpenOptions) -> io::Result<std::fs::File> {
    let file = options.mode(0o600).custom_flags(libc::O_NONBLOCK).open(path)?;
    if file.metadata()?.is_file() { Ok(file) } else { Err(io::Error::other("not a regular file")) }
}

/// The whole file or an error, never the entries before a bad one. A missing or empty file holds nothing.
pub fn load(path: &Path) -> Result<Kept, String> {
    let mut text = String::new();
    let read = open(path, OpenOptions::new().read(true)).and_then(|file| {
        let read = file.take(LARGEST + 1).read_to_string(&mut text)?;
        if read as u64 > LARGEST { Err(io::Error::other("larger than 1 MiB")) } else { Ok(read) }
    });
    match read {
        Ok(0) => return Ok(Kept::new()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Kept::new()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
        Ok(_) => {}
    }
    let kept: Kept = serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?;
    for (id, settings) in &kept {
        Change::check(settings).map_err(|err| format!("{}: {id:?}: {err}", path.display()))?;
    }
    Ok(kept)
}

/// Loads, edits and saves the file with no other Mantle in between.
pub fn update(path: &Path, edit: impl FnOnce(&mut Kept) -> Result<(), String>) -> Result<(), String> {
    let named = |err: io::Error| format!("{}: {err}", path.display());
    let directory = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(directory).map_err(named)?;
    // The directory: `write_atomic` replaces the file, and a lock on the old one would not hold.
    let lock = std::fs::File::open(directory).map_err(named)?;
    // Another Mantle holds it for milliseconds. Whoever holds it longer must not stop the countdown.
    let taken = (0..50).any(|_| {
        let taken = lock.try_lock().is_ok();
        if !taken {
            std::thread::sleep(Duration::from_millis(20));
        }
        taken
    });
    if !taken {
        return Err(format!("{} is locked by another program", directory.display()));
    }
    let mut kept = load(path)?;
    edit(&mut kept)?;
    let text = serde_json::to_vec_pretty(&kept).map_err(|err| named(err.into()))?;
    // `write_atomic` keeps the old file's mode, so settle that first.
    let file = open(path, OpenOptions::new().append(true).create(true)).map_err(named)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(named)?;
    shared::write_atomic(path, &text).map_err(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scaled(scale: f64) -> OutputSettings {
        OutputSettings { scale: Some(scale), ..OutputSettings::default() }
    }

    fn put(path: &Path, id: &str, scale: f64) -> Result<(), String> {
        update(path, |kept| {
            kept.insert(id.into(), scaled(scale));
            Ok(())
        })
    }

    #[test]
    fn a_kept_file_is_private_and_reads_back_whatever_the_names_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/outputs.json");
        assert_eq!(load(&path), Ok(Kept::new()), "missing");
        let hostile = "Evil\" }) os.execute(\"id\") --\n; exec id \\ $HOME";
        put(&path, hostile, 1.5).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        put(&path, "eDP-1", 2.0).unwrap();
        assert_eq!(load(&path), Ok(Kept::from([(hostile.into(), scaled(1.5)), ("eDP-1".into(), scaled(2.0))])));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "a temporary was left");
        assert!(update(&path, |_| Err("no".into())).is_err());
        assert_eq!(load(&path).unwrap().len(), 2, "a refused edit saves nothing");
    }

    #[test]
    fn two_shells_saving_at_once_lose_neither_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        std::thread::scope(|scope| {
            for shell in 0..8 {
                let path = &path;
                scope.spawn(move || put(path, &format!("DP-{shell}"), 1.0).unwrap());
            }
        });
        assert_eq!(load(&path).unwrap().len(), 8);
    }

    #[test]
    fn one_bad_entry_refuses_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outputs.json");
        for bad in [r#""B":{"scale":99}"#, r#""B":{"mode":"1x1; exec id"}"#, r#""B":{"scal":2}"#, r#""B""#] {
            std::fs::write(&path, format!(r#"{{"A":{{"scale":2.0}},{bad}}}"#)).unwrap();
            assert!(load(&path).is_err(), "{bad}");
            assert!(put(&path, "C", 1.0).is_err(), "{bad}");
        }
        std::fs::write(&path, "").unwrap();
        assert_eq!(load(&path), Ok(Kept::new()));
    }

    #[test]
    fn only_a_small_regular_file_is_read_and_a_link_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("dotfile"), dir.path().join("link"));
        std::fs::write(&target, r#"{"A":{"scale":2.0}}"#).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(load(&link).unwrap()["A"], scaled(2.0));
        put(&link, "A", 1.5).unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(load(&target).unwrap()["A"], scaled(1.5));

        let big = dir.path().join("big");
        std::fs::write(&big, format!("{}{{}}", " ".repeat((1 << 20) - 2))).unwrap();
        assert_eq!(load(&big), Ok(Kept::new()), "1 MiB");
        std::fs::write(&big, format!("{}{{}}", " ".repeat((1 << 20) - 1))).unwrap();
        assert!(load(&big).is_err());
        let fifo = dir.path().join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let (sent, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(load(&fifo).is_err()));
        assert_eq!(answered.recv_timeout(std::time::Duration::from_secs(5)), Ok(true), "a FIFO blocked the reader");
    }
}
