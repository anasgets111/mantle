//! What a dead Supervisor leaves the next one: the changes it still had to undo, and the screens it had
//! turned off.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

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

/// In the runtime directory, named after the compositor instance: another one never saw the changes. Its
/// lock ends with the process, so a second shell on the same compositor leaves a live one alone.
/// One line per [`Journal::write`]; the last whole one counts, so a torn write loses only itself.
pub struct Journal {
    path: PathBuf,
    file: Option<File>,
    written: Ledger,
}

/// The part of a journal's name after `outputs-`: the last part of the compositor's socket path or
/// signature, which its pid or start time makes its own.
pub fn name(instance: &str) -> String {
    let plain = |c: char| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' };
    let last = instance.rsplit('/').next().unwrap_or_default();
    format!("outputs-{}", last.chars().map(plain).collect::<String>())
}

impl Journal {
    /// Takes over what a dead Supervisor left.
    pub fn recover(path: PathBuf) -> (Self, Ledger) {
        let mut journal = Self { path, file: None, written: Ledger::default() };
        // Never through a link, and never waiting on a FIFO: nobody but Mantle makes this file.
        let mut options = OpenOptions::new();
        let options = options.read(true).append(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let Ok(mut file) = options.open(&journal.path) else { return (journal, Ledger::default()) };
        if crate::instance::take_lock(&file).is_err() {
            return (journal, Ledger::default());
        }
        let mut bytes = Vec::new();
        let _ = file.read_to_end(&mut bytes);
        journal.file = Some(file);
        let last = bytes.rsplit(|&byte| byte == b'\n').find_map(|line| serde_json::from_slice::<Ledger>(line).ok());
        match last {
            Some(ledger) => journal.written = ledger,
            None => {
                debug!("dropped a broken screen journal");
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
        // A line break first: a torn write before this one left no end to its line.
        let mut line = vec![b'\n'];
        serde_json::to_writer(&mut line, &ledger).map_err(io::Error::other)?;
        line.push(b'\n');
        let file = self.file.as_mut().expect("opened above");
        file.write_all(&line)?;
        file.sync_data()?;
        self.written = ledger;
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
    use crate::capabilities::test_support::until_unlocked;

    fn ledger(scale: f64) -> Ledger {
        let back = Change { scale: Some(scale), ..Change::default() };
        Ledger { undo: vec![Debt { monitor: Monitor::default(), back, asked: Change::default() }], dark: Vec::new() }
    }

    #[test]
    fn the_last_whole_line_is_recovered_and_never_from_a_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let (mut live, nothing) = Journal::recover(path.clone());
        assert_eq!(nothing, Ledger::default());
        live.write(ledger(9.0)).unwrap();
        live.write(ledger(1.0)).unwrap();
        live.file.as_mut().unwrap().write_all(b"{\"undo\":[],\"da").unwrap();

        let (mut second, seen) = Journal::recover(path.clone());
        assert!(seen == Ledger::default() && path.exists(), "the owner still runs");
        assert!(second.write(ledger(2.0)).is_err());

        drop(live);
        until_unlocked(&path);
        let (next, seen) = Journal::recover(path.clone());
        assert_eq!(seen, ledger(1.0));
        drop(next);

        // Torn inside a character, as a screen's name can be.
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"undo\":\"\xc3").unwrap();
        until_unlocked(&path);
        let (mut next, seen) = Journal::recover(path.clone());
        assert_eq!(seen, ledger(1.0));
        next.write(ledger(3.0)).unwrap();
        drop(next);
        until_unlocked(&path);
        assert_eq!(Journal::recover(path.clone()).1, ledger(3.0), "a write after a tear is its own line");
        std::fs::write(&path, "{").unwrap();
        until_unlocked(&path);
        let (_, seen) = Journal::recover(path.clone());
        assert!(seen == Ledger::default() && !path.exists(), "a broken one is dropped");
        assert_eq!(name("/run/user/1/sway-ipc.1.42.sock"), "outputs-sway-ipc.1.42.sock");
        assert_eq!(name("4f_17 a\n"), "outputs-4f_17_a_");
    }

    #[test]
    fn an_empty_ledger_removes_the_file_and_a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, target) = (dir.path().join("journal"), dir.path().join("target"));
        let (mut journal, _) = Journal::recover(path.clone());
        journal.write(ledger(1.0)).unwrap();
        journal.write(Ledger::default()).unwrap();
        assert!(!path.exists());
        let (mut other, _) = Journal::recover(target.clone());
        other.write(ledger(2.0)).unwrap();
        drop(other);
        let before = std::fs::read(&target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(journal.write(ledger(1.0)).is_err());
        assert_eq!(Journal::recover(path).1, Ledger::default());
        assert_eq!(std::fs::read(&target).unwrap(), before);
    }
}
