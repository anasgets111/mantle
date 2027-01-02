use shared::{error, warn};

const ASKED: &[u8] = b"asked";

/// The one lock fact outliving Supervisor (ADR-0060): `$XDG_RUNTIME_DIR/mantle/session-locked-$WAYLAND_DISPLAY`
/// exists while that compositor may be locked. After restart `LockState::default()` would make `active` false
/// and paint behind an invisible fallback (ADR-0058, 0059). A file suffices for this boolean and
/// survives `SIGKILL`; runtime dir bounds staleness to the last session.
pub struct SessionLockedFlag {
    path: std::path::PathBuf,
}

impl SessionLockedFlag {
    /// Marker at an explicit path. `main.rs` uses [`shared::session_locked_flag_path`]; tests use a
    /// temporary directory.
    pub fn at(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    /// Whether the compositor may be locked: the last write said so, or the marker cannot be read.
    /// An extra relock costs a password; a missed one leaves a lock with nothing drawn on it.
    pub fn is_set(&self) -> bool {
        self.path.try_exists().unwrap_or(true)
    }

    /// Marks a lock asked for but not yet sent: nothing can be held, so a restart asks for it afresh, and a
    /// config that cannot lock clears it. [`Self::set`] overwrites it.
    pub fn set_asked(&self) {
        if let Err(err) = std::fs::write(&self.path, ASKED) {
            error!("could not write {}; a restart before the lock is up will not lock: {err}", self.path.display());
        }
    }

    /// Whether the marker is [`Self::set_asked`]'s. Anything else set may be held.
    pub fn is_only_asked(&self) -> bool {
        std::fs::read(&self.path).is_ok_and(|content| content == ASKED)
    }

    /// On a stop the user asked for: a lock never sent ends with the shell, or the next start would lock the
    /// screen. A marker that may mean a held lock stays.
    pub fn forget_asked(&self) {
        if self.is_only_asked() {
            self.set(false);
        }
    }

    /// Idempotent both ways. Set before a lock is sent, so a Supervisor that dies before the answer
    /// still leaves it (the compositor may have granted the lock); cleared only by a report that
    /// proves the lock gone. A missed set leaves a restarted Supervisor blind to a lock, a missed
    /// clear costs one password prompt; both are logged.
    pub fn set(&self, locked: bool) {
        if locked {
            if let Err(err) = std::fs::File::create(&self.path) {
                // ponytail: only logged, so a crash leaves the successor idle; upgrade: retry, show in rescue.
                error!(
                    "could not write {} ; a Supervisor restart will not know the session is locked: {err}",
                    self.path.display()
                );
            }
        } else if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!("could not remove {} ; the next Supervisor start will lock the screen: {err}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_forgets_a_lock_only_asked_for_and_never_one_that_may_be_held() {
        let dir = tempfile::tempdir().unwrap();
        let flag = SessionLockedFlag::at(dir.path().join("session-locked"));
        flag.set_asked();
        flag.forget_asked();
        assert!(!flag.is_set(), "the next start would lock the screen");
        flag.set_asked();
        flag.set(true);
        flag.forget_asked();
        assert!(flag.is_set(), "the next start would not retake a held lock");
    }

    #[test]
    fn a_marker_that_cannot_be_read_reads_as_set() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-directory");
        std::fs::File::create(&file).unwrap();
        assert!(SessionLockedFlag::at(file.join("session-locked")).is_set());
    }
}
