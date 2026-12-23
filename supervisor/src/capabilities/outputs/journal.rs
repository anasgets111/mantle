//! What a dead Supervisor leaves the next one: the changes it still had to undo, and the screens it had
//! turned off.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use shared::debug;

use super::model::{Change, Monitor};

/// One screen's way back, as numbers: a mode the screen does not list is still the one it had.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Debt {
    pub monitor: Monitor,
    pub back: Change,
    /// What the screen shows as long as this is owed.
    pub asked: Change,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub undo: Vec<Debt>,
    /// Screens Mantle turned off, however that came about.
    pub dark: Vec<Debt>,
}

/// One line per [`Journal::write`]; the last whole one counts, so a torn write loses only itself.
#[derive(Serialize, Deserialize)]
struct Entry {
    instance: String,
    ledger: Ledger,
}

/// In the runtime directory, named after the compositor instance: another one never saw the changes. Its
/// lock ends with the process, so a second shell on the same compositor leaves a live one alone.
pub struct Journal {
    path: PathBuf,
    instance: String,
    file: Option<File>,
    written: Ledger,
}

/// The part of a journal's name after `outputs-`: the last part of the compositor's socket path or
/// signature, which its pid or start time makes its own.
fn plain(text: &str) -> String {
    let plain = |c: char| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' };
    text.chars().map(plain).collect()
}

pub fn name(instance: &str) -> String {
    format!("outputs-{}", plain(instance.rsplit('/').next().unwrap_or_default()))
}

/// Removes the journals in `dir` of compositors that no longer run, all but `own`: nothing they changed is
/// left, and no later compositor has their name.
pub fn sweep(dir: &Path, own: &Path, proc_root: &Path) {
    // Every bound socket. The compositor's own is one, and its path holds the name.
    let Ok(sockets) = std::fs::read(proc_root.join("net/unix")) else { return };
    let sockets = plain(&String::from_utf8_lossy(&sockets));
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(instance) = file_name.strip_prefix("outputs-") else { continue };
        if entry.path() == own || sockets.contains(instance) {
            continue;
        }
        let mut options = OpenOptions::new();
        let options = options.append(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let Ok(file) = options.open(entry.path()) else { continue };
        if crate::instance::take_lock(&file).is_ok() {
            debug!("removing {file_name}: its compositor is gone");
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Journal {
    /// Takes over what a dead Supervisor left.
    pub fn recover(path: PathBuf, instance: String) -> (Self, Ledger) {
        let mut journal = Self { path, instance, file: None, written: Ledger::default() };
        // Never through a link, and never waiting on a FIFO: nobody but Mantle makes this file.
        let mut options = OpenOptions::new();
        let options = options.read(true).append(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let Ok(mut file) = options.open(&journal.path) else { return (journal, Ledger::default()) };
        if crate::instance::take_lock(&file).is_err() {
            return (journal, Ledger::default());
        }
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        journal.file = Some(file);
        let last = text.lines().rev().find_map(|line| serde_json::from_str::<Entry>(line).ok());
        match last.filter(|entry| entry.instance == journal.instance) {
            Some(entry) => journal.written = entry.ledger,
            None => {
                debug!("dropped a screen journal that is broken or another compositor instance's");
                journal.clear();
            }
        }
        let ledger = journal.written.clone();
        (journal, ledger)
    }

    /// Records `ledger` when it differs from the last one; an empty one removes the file.
    pub fn write(&mut self, ledger: Ledger) -> io::Result<()> {
        if ledger == self.written {
            return Ok(());
        }
        if ledger == Ledger::default() {
            self.clear();
            return Ok(());
        }
        if self.file.is_none() {
            let mut options = OpenOptions::new();
            let file = options.append(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&self.path)?;
            crate::instance::take_lock(&file).map_err(|_| io::Error::other("another Mantle is changing screens"))?;
            self.file = Some(file);
        }
        let entry = Entry { instance: self.instance.clone(), ledger };
        let mut line = serde_json::to_vec(&entry).map_err(io::Error::other)?;
        line.push(b'\n');
        let file = self.file.as_mut().expect("opened above");
        file.write_all(&line)?;
        file.sync_data()?;
        self.written = entry.ledger;
        Ok(())
    }

    fn clear(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.path);
        }
        self.written = Ledger::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(scale: f64) -> Ledger {
        let back = Change { scale: Some(scale), ..Change::default() };
        Ledger { undo: vec![Debt { monitor: Monitor::default(), back, asked: Change::default() }], dark: Vec::new() }
    }

    #[test]
    fn the_last_whole_line_is_recovered_by_the_same_instance_and_never_from_a_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (mut live, nothing) = Journal::recover(path.clone(), "one".into());
        assert_eq!(nothing, Ledger::default());
        live.write(ledger(9.0)).unwrap();
        live.write(ledger(1.0)).unwrap();
        live.file.as_mut().unwrap().write_all(b"{\"instance\":\"one\",\"led").unwrap();

        let (mut second, seen) = Journal::recover(path.clone(), "one".into());
        assert!(seen == Ledger::default() && path.exists(), "the owner still runs");
        assert!(second.write(ledger(2.0)).is_err());

        drop(live);
        let (next, seen) = Journal::recover(path.clone(), "one".into());
        assert_eq!(seen, ledger(1.0));
        drop(next);
        let (_, seen) = Journal::recover(path.clone(), "two".into());
        assert!(seen == Ledger::default() && !path.exists(), "another instance's is dropped");
    }

    #[test]
    fn a_journal_is_named_after_its_compositor_and_goes_when_that_is_gone() {
        assert_eq!(name("/run/user/1/sway-ipc.1.42.sock"), "outputs-sway-ipc.1.42.sock");
        assert_eq!(name("4f_17 a\n"), "outputs-4f_17_a_");
        let (dir, proc_root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = |instance: &str| dir.path().join(name(instance));
        let (dead, running) = ("/run/user/1/sway-ipc.1.41.sock", "/run/user/1/sway-ipc.1.42.sock");
        let write = |instance: &str| {
            let (mut journal, _) = Journal::recover(at(instance), instance.into());
            journal.write(ledger(1.0)).unwrap();
            journal
        };
        for instance in [dead, running, "4f_17_a", "mine"] {
            drop(write(instance));
        }
        let live = write("/run/user/1/sway-ipc.1.40.sock");
        std::fs::write(dir.path().join("shell.log"), "").unwrap();
        let left = || {
            let mut left: Vec<_> = dir.path().read_dir().unwrap().map(|entry| entry.unwrap().file_name()).collect();
            left.sort();
            left
        };
        sweep(dir.path(), &at("mine"), proc_root.path());
        assert_eq!(left().len(), 6, "nothing is known to be gone");
        std::fs::create_dir(proc_root.path().join("net")).unwrap();
        let sockets =
            format!("0: 2 0 10000 1 1 5 {running}\n0: 2 0 10000 1 1 6 /run/user/1/hypr/4f_17_a/.socket.sock\n");
        std::fs::write(proc_root.path().join("net/unix"), sockets).unwrap();
        sweep(dir.path(), &at("mine"), proc_root.path());
        let expected = [
            "outputs-4f_17_a",
            "outputs-mine",
            "outputs-sway-ipc.1.40.sock",
            "outputs-sway-ipc.1.42.sock",
            "shell.log",
        ];
        assert_eq!(left(), expected);
        drop(live);
    }

    #[test]
    fn an_empty_ledger_removes_the_file_and_a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, target) = (dir.path().join("journal"), dir.path().join("target"));
        let (mut journal, _) = Journal::recover(path.clone(), "one".into());
        journal.write(ledger(1.0)).unwrap();
        journal.write(Ledger::default()).unwrap();
        assert!(!path.exists());
        let (mut other, _) = Journal::recover(target.clone(), "one".into());
        other.write(ledger(2.0)).unwrap();
        drop(other);
        let before = std::fs::read(&target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(journal.write(ledger(1.0)).is_err());
        assert_eq!(Journal::recover(path, "one".into()).1, Ledger::default());
        assert_eq!(std::fs::read(&target).unwrap(), before);
    }
}
