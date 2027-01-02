//! One install: the package manager's root command, detached from the shell and logging to
//! `$XDG_RUNTIME_DIR/mantle/install.log`. That file is all anyone knows of an install, so the shell
//! that started it and one started later follow it alike: it runs while its log is locked and has no
//! [`end_line`].

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use shared::state::updates::UpdatesState;
use shared::warn;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use super::backend::{Backend, InstallCommand, InstallStep};
use crate::capabilities::{epoch_seconds, replace};
use crate::process::registry::MAX_LINE_BYTES;

/// Tail length for [`UpdatesState::install_log`]. Enough to hold a failure and nearby lines; a
/// 2,000-package run belongs in a file, not a state payload reserialized on every progress line.
const LOG_TAIL_LINES: usize = 200;
/// Bytes kept of each `install_log` line, so a full tail of escaped binary output fits one frame;
/// `install.log` keeps the whole line.
const MAX_LOG_LINE_BYTES: usize = 4096;
/// How often the log is read, and so the least gap between `install_log` pushes (#186).
const LOG_POLL: Duration = Duration::from_millis(100);

/// Runs the installer, then writes the [`end_line`]: the exit code reaches only its parent, which
/// has to outlive the shell. `$?` expands before `date` runs.
const RECORD_EXIT: &str = r#""$@"; printf '\nmantle: exit %s %s\n' $? "$(date +%s)""#;

/// The exit code and end time [`RECORD_EXIT`] wrote, if `line` is its line.
// ponytail: an installer that prints such a line itself ends the display early; the package
// manager's own lock still refuses a second install. Upgrade: a random token per install.
fn end_line(line: &str) -> Option<(i32, i64)> {
    let (code, at) = line.strip_prefix("mantle: exit ")?.split_once(' ')?;
    Some((code.parse().ok()?, at.parse().ok()?))
}

/// Never through a symlink planted at the log's path.
fn open(log: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW).open(log)
}

/// Runs `backend`'s install command as root on the live system and follows it to its end. An install
/// already running, started by another shell, is followed instead. Assumes
/// `UpdatesController::install`'s atomic check-and-set put `state.installing` up.
pub(super) async fn run_install(
    backend: Arc<dyn Backend>,
    state: Arc<Mutex<UpdatesState>>,
    events: UnboundedSender<()>,
    log: Result<PathBuf, String>,
) {
    let follower = log.and_then(|log| {
        let started = if is_running(&log) { Ok(()) } else { start(&backend.install_command(), &log) };
        started.and_then(|()| Follower::open(&log)).map_err(|err| format!("{}: {err}", log.display()))
    });
    match follower {
        Ok(follower) => follower.follow(backend, state, events).await,
        Err(err) => {
            let message = format!("cannot start the install: {err}");
            warn!("{message}");
            let mut guard = state.lock().expect("mutex poisoned");
            guard.installing = false;
            guard.install_error = Some(message);
            drop(guard);
            let _ = events.send(());
        }
    }
}

/// Locked with no [`end_line`]. The lock alone is not enough: a process the installer left behind,
/// such as a build daemon, keeps it.
fn is_running(log: &Path) -> bool {
    let Ok(mut file) = open(log, OpenOptions::new().read(true)) else { return false };
    // Before the read, which then holds all that an installer gone by now wrote.
    let locked = crate::instance::is_locked(&file).unwrap_or(false);
    let mut text = Vec::new();
    locked
        && file.read_to_end(&mut text).is_ok()
        && !String::from_utf8_lossy(&text).lines().any(|l| end_line(l).is_some())
}

/// Starts `command` writing into a new `log`. The installer inherits a lock on the log with the fd,
/// so the lock lasts as long as it does, even if [`RECORD_EXIT`]'s shell is killed. No pipe, so our
/// exit cannot SIGPIPE it. A process the last install left running keeps writing to the old, unlinked log.
// ponytail: two Supervisors installing in the same instant can race the unlink and the lock; the
// package manager's own lock stops the second. Upgrade: a lock file beside the log.
fn start(command: &InstallCommand, log: &Path) -> std::io::Result<()> {
    // Refuses a symlink or anything else that is not our log, rather than unlinking it.
    match open(log, OpenOptions::new().append(true)) {
        Ok(_) => std::fs::remove_file(log)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let file = open(log, OpenOptions::new().append(true).create_new(true))?;
    crate::instance::take_lock(&file)?;
    let mut installer = Command::new("sh");
    installer.args(["-c", RECORD_EXIT, "sh", &command.program]).args(&command.arguments);
    // It outlives the shell, one that restarts after a panic included.
    crate::launch::in_new_session(installer.as_std_mut());
    // Dropping the child leaves it running; tokio still reaps it.
    installer.stdin(Stdio::null()).stdout(file.try_clone()?).stderr(file).spawn()?;
    Ok(())
}

/// Reads an install's log into `UpdatesState`, from its first line.
pub(super) struct Follower {
    file: File,
    started: Option<i64>,
    /// The line read so far, its newline not yet written; at most [`MAX_LINE_BYTES`].
    line: Vec<u8>,
    progress: InstallStep,
}

impl Follower {
    pub(super) fn open(log: &Path) -> std::io::Result<Self> {
        let file = open(log, OpenOptions::new().read(true))?;
        let started = file.metadata()?.created().ok().map(epoch_seconds);
        Ok(Self { file, started, line: Vec::new(), progress: InstallStep::default() })
    }

    /// [`Self::step`]s until the install ends.
    pub(super) async fn follow(
        mut self,
        backend: Arc<dyn Backend>,
        state: Arc<Mutex<UpdatesState>>,
        events: UnboundedSender<()>,
    ) {
        while self.step(&*backend, &state, &events) {
            tokio::time::sleep(LOG_POLL).await;
        }
    }

    /// Reads what the log gained: progress is parsed into `state` and the last [`LOG_TAIL_LINES`]
    /// lines kept in `install_log`, in one push however many lines came. Whether the install still runs.
    pub(super) fn step(
        &mut self,
        backend: &dyn Backend,
        state: &Mutex<UpdatesState>,
        events: &UnboundedSender<()>,
    ) -> bool {
        // Before the read, which then holds all that an installer gone by now wrote.
        let locked = crate::instance::is_locked(&self.file).unwrap_or(false);
        let mut guard = state.lock().expect("mutex poisoned");
        let mut changed = false;
        let mut end = None;
        let mut buffer = [0; 8192];
        'read: while let Ok(read @ 1..) = self.file.read(&mut buffer) {
            for part in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
                let text = part.strip_suffix(b"\n").unwrap_or(part);
                let room = MAX_LINE_BYTES as usize - self.line.len();
                self.line.extend_from_slice(&text[..text.len().min(room)]);
                if text.len() < part.len() {
                    end = self.take_line(backend, &mut guard);
                    changed = true;
                    if end.is_some() {
                        break 'read;
                    }
                }
            }
        }
        let running = locked && end.is_none();
        if !running {
            if !self.line.is_empty() && end.is_none() {
                self.take_line(backend, &mut guard);
            }
            self.finish(end, &mut guard);
        }
        changed |= replace(&mut guard.installing, running) | replace(&mut guard.install_started_at, self.started);
        if changed || !running {
            drop(guard);
            let _ = events.send(());
        }
        running
    }

    /// Hands the finished line to `state`, or returns it as the [`end_line`].
    fn take_line(&mut self, backend: &dyn Backend, state: &mut UpdatesState) -> Option<(i32, i64)> {
        let line = String::from_utf8_lossy_owned(std::mem::take(&mut self.line));
        let end = end_line(&line);
        if end.is_none() {
            if backend.parse_install_step(&mut self.progress, &line) {
                state.install_current_step = self.progress.current;
                state.install_total_steps = self.progress.total;
                state.install_current_package = self.progress.package.clone();
            }
            push_log_line(&mut state.install_log, line);
        }
        end
    }

    /// Without an `end` the result is unknown: a killed [`RECORD_EXIT`], or an install by a Mantle
    /// that wrote no end line.
    fn finish(&self, end: Option<(i32, i64)>, state: &mut UpdatesState) {
        let written = || self.file.metadata().and_then(|meta| meta.modified()).unwrap_or_else(|_| SystemTime::now());
        state.install_finished_at = Some(end.map_or_else(|| epoch_seconds(written()), |(_, at)| at));
        // A shell reports a signal as 128 plus its number.
        state.install_exit_code = end.map(|(code, _)| code).filter(|code| !(129..=192).contains(code));
        // The newline before the end line, there for output that ends without one.
        state.install_log.pop_if(|line| end.is_some() && line.is_empty());
        // `installing` is down when a later shell reads an old result, already logged.
        if state.installing && state.install_exit_code != Some(0) {
            let code = end.map_or("an unknown result".to_string(), |(code, _)| format!("exit code {code}"));
            warn!("install ended with {code}: {}", state.install_log.last().map_or("", String::as_str));
        }
    }
}

/// Appends to the install-log tail, dropping its oldest line at capacity. Keep a `Vec`, not a
/// `VecDeque`: the state serializes as a JSON array, and shifting 200 pointers is not the cost
/// here.
fn push_log_line(log: &mut Vec<String>, mut line: String) {
    if log.len() >= LOG_TAIL_LINES {
        log.remove(0);
    }
    line.truncate(line.floor_char_boundary(MAX_LOG_LINE_BYTES));
    log.push(line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::{poll_until, within};
    use crate::capabilities::updates::UpdatesController;
    use crate::capabilities::updates::controller::tests::STUB;
    use crate::process;

    fn sh(script: &str) -> InstallCommand {
        InstallCommand { program: "sh".into(), arguments: process::sh_args(script) }
    }

    fn temp_log() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("install.log");
        (dir, log)
    }

    /// Shell that waits, within a bound, for `path` to exist.
    fn wait_file(path: &Path) -> String {
        format!("i=0; while [ ! -e '{}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done", path.display())
    }

    /// The state once the install writing `log` ended.
    async fn follow(backend: Arc<dyn Backend>, log: &Path) -> UpdatesState {
        let state = Arc::new(Mutex::new(UpdatesState::default()));
        let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        within(Follower::open(log).unwrap().follow(backend, state.clone(), events)).await;
        state.lock().unwrap().clone()
    }

    /// The controller of a shell starting now.
    fn restarted(log: &Path) -> UpdatesController {
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        UpdatesController::with_backend(Some(Arc::new(STUB)), PathBuf::new(), Ok(log.into()), events)
    }

    #[tokio::test]
    async fn a_restarted_shell_shows_the_running_install_to_its_end_and_a_later_one_its_result() {
        let (dir, log) = temp_log();
        let go = dir.path().join("go");
        let before = epoch_seconds(SystemTime::now());
        start(&sh(&format!("echo first; {}; echo last >&2; exit 3", wait_file(&go))), &log).unwrap();
        poll_until(|| std::fs::read_to_string(&log).ok().filter(|text| text == "first\n")).await;

        let shell = restarted(&log);
        let running = shell.snapshot().clone();
        assert!(running.installing, "known before the first push");
        assert_eq!(running.install_log, ["first"]);
        assert_eq!(running.install_finished_at, None);
        // Asked again, it goes on following the one that runs.
        shell.install().await;
        let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        let other = Arc::new(Mutex::new(UpdatesState { installing: true, ..Default::default() }));
        let joined = tokio::spawn(run_install(Arc::new(STUB), other.clone(), events, Ok(log.clone())));

        std::fs::write(&go, "").unwrap();
        let ended = poll_until(|| Some(shell.snapshot().clone()).filter(|state| !state.installing)).await;
        within(joined).await.unwrap();
        assert_eq!(ended.install_log, ["first", "last"], "both streams, and not the end line");
        assert_eq!(ended.install_exit_code, Some(3));
        assert!(ended.install_started_at.is_none_or(|at| at >= before - 1));
        assert!(ended.install_finished_at.unwrap() >= before);
        for (case, state) in
            [("another shell", other.lock().unwrap().clone()), ("a later one", restarted(&log).snapshot().clone())]
        {
            assert_eq!(state.install_log, ended.install_log, "{case}");
            assert_eq!(state.install_exit_code, Some(3), "{case}");
            assert_eq!(state.install_finished_at, ended.install_finished_at, "{case}");
            assert!(!state.installing, "{case}");
        }
    }

    /// A Supervisor restarted after a panic ends the groups it inherits, but never an install.
    #[tokio::test]
    async fn a_running_install_is_not_among_the_programs_a_panic_restart_ends() {
        let (dir, log) = temp_log();
        let go = dir.path().join("go");
        start(&sh(&format!("echo $PPID; {}", wait_file(&go))), &log).unwrap();
        let recorder: i32 = poll_until(|| std::fs::read_to_string(&log).ok()?.trim().parse().ok()).await;
        let ended = crate::crash::group_leaders_under(Path::new("/proc"), std::process::id(), 0);
        std::fs::write(&go, "").unwrap();
        assert!(!ended.iter().any(|(pid, _)| pid.as_raw() == recorder), "the update would be killed halfway");
        assert_eq!(follow(Arc::new(STUB), &log).await.install_exit_code, Some(0));
    }

    #[tokio::test]
    async fn an_exit_code_is_recorded_and_a_signal_has_none() {
        for (script, code) in [
            ("printf unterminated", Some(0)),
            ("echo unterminated; exit 126", Some(126)),
            ("echo unterminated; no-such-program", Some(127)),
            ("echo unterminated; kill -9 $$", None),
        ] {
            let (_dir, log) = temp_log();
            start(&sh(script), &log).unwrap();
            let state = follow(Arc::new(STUB), &log).await;
            assert_eq!(state.install_exit_code, code, "{script}");
            assert_eq!(state.install_log[0], "unterminated", "{script}");
            assert!(state.install_finished_at.is_some(), "{script}");
        }
    }

    #[tokio::test]
    async fn an_install_whose_end_line_never_comes_ends_with_its_lock_and_no_code() {
        let (dir, log) = temp_log();
        let go = dir.path().join("go");
        // What `start` leaves once its recording shell is killed: the installer alone on the log.
        let file = open(&log, OpenOptions::new().append(true).create_new(true)).unwrap();
        crate::instance::take_lock(&file).unwrap();
        let mut installer = Command::new("sh");
        installer.args(["-c", &format!("{}; printf cut", wait_file(&go))]).stdout(file).spawn().unwrap();
        drop(installer);

        let shell = restarted(&log);
        assert!(shell.snapshot().installing);
        std::fs::write(&go, "").unwrap();
        let ended = poll_until(|| Some(shell.snapshot().clone()).filter(|state| !state.installing)).await;
        assert_eq!(ended.install_exit_code, None);
        assert!(ended.install_finished_at.is_some());
        assert_eq!(ended.install_log, ["cut"], "a last line without its newline is kept");
    }

    #[tokio::test]
    async fn a_process_the_installer_leaves_running_neither_refuses_nor_writes_into_the_next_install() {
        let (dir, log) = temp_log();
        let (go, wrote) = (dir.path().join("go"), dir.path().join("wrote"));
        // A build daemon: it keeps the installer's stdout, and so the locked log, after the installer exits.
        start(&sh(&format!("({}; echo late; touch '{}') & echo started", wait_file(&go), wrote.display())), &log)
            .unwrap();
        assert_eq!(follow(Arc::new(STUB), &log).await.install_exit_code, Some(0));
        assert!(!restarted(&log).snapshot().installing, "the daemon holds the lock, but the install ended");
        assert!(!is_running(&log));

        start(&sh(&format!("echo next; {}; echo done", wait_file(&wrote))), &log).unwrap();
        std::fs::write(&go, "").unwrap();
        let next = follow(Arc::new(STUB), &log).await;
        assert!(wrote.exists(), "the daemon wrote before the next install ended");
        assert_eq!(next.install_log, ["next", "done"], "the daemon's late line is not the next install's");
    }

    #[tokio::test]
    async fn a_symlink_planted_at_the_install_log_is_not_followed() {
        let (dir, log) = temp_log();
        let target = dir.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &log).unwrap();

        let state = Arc::new(Mutex::new(UpdatesState { installing: true, ..Default::default() }));
        let (events, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        run_install(Arc::new(STUB), state.clone(), events, Ok(log)).await;

        let state = state.lock().unwrap().clone();
        assert!(!state.installing);
        assert!(state.install_error.is_some());
        assert_eq!(events_rx.try_recv().ok(), Some(()));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[tokio::test]
    async fn pacman_piped_install_counts_packages() {
        use crate::capabilities::updates::pacman::PacmanBackend;

        let backend = Arc::new(PacmanBackend::new(None));
        // Reconstructed from pacman's C-locale summary and package-operation callbacks.
        for (transcript, expected, exit_code) in [
            ("Packages (2) a-1 b-1\nupgrading a...\nremoving old files...\n", (1, 2, "a"), 0),
            (
                "Packages (5) old-1 [removal] new-2 kvantum-2 linux-2 lib-1
:: Processing package changes...
removing old...
installing new...
upgrading kvantum...
reinstalling linux...
downgrading lib...
",
                (5, 5, "lib"),
                0,
            ),
            (
                "Packages (2) first-1 second-1
installing first...
Packages (1) helper-1
installing helper...
",
                (1, 1, "helper"),
                0,
            ),
            // `VerbosePkgLists` in pacman.conf.
            (
                "Package (2)    New Version  Net Change  Download Size

core/iana-etc  20260617-1     4.02 MiB       0.39 MiB
core/tzdata    2026b-1        1.71 MiB       0.42 MiB

installing iana-etc...
installing tzdata...
",
                (2, 2, "tzdata"),
                0,
            ),
            ("", (0, 0, ""), 1),
            (
                "upgrading orphan...
",
                (0, 0, "orphan"),
                0,
            ),
        ] {
            let (_dir, log) = temp_log();
            let script = format!("cat <<'PACMAN'\n{transcript}PACMAN\nexit {exit_code}");
            start(&sh(&script), &log).unwrap();
            let snapshot = follow(backend.clone(), &log).await;
            assert_eq!(
                (
                    snapshot.install_current_step,
                    snapshot.install_total_steps,
                    snapshot.install_current_package.as_str()
                ),
                expected,
            );
            assert_eq!(snapshot.install_exit_code, Some(exit_code));
            assert_eq!(snapshot.install_log, transcript.lines().collect::<Vec<_>>());
        }
    }

    /// #186: however many lines a poll finds, it pushes once, and a poll that finds none does not push.
    #[test]
    fn a_burst_of_install_log_lines_is_one_push_and_a_line_cut_by_a_poll_stays_whole() {
        use std::io::Write;
        let (_dir, log) = temp_log();
        let mut file = open(&log, OpenOptions::new().append(true).create_new(true)).unwrap();
        crate::instance::take_lock(&file).unwrap();
        let state = Mutex::new(UpdatesState::default());
        let (events, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut follower = Follower::open(&log).unwrap();
        let mut step = |running| {
            assert_eq!(follower.step(&STUB, &state, &events), running);
            let pushes = std::iter::from_fn(|| events_rx.try_recv().ok()).count();
            (pushes, state.lock().unwrap().install_log.clone())
        };

        // A silent wait, for a password say, has its start time at once.
        state.lock().unwrap().installing = true;
        let started = std::fs::metadata(&log).unwrap().created().ok().map(epoch_seconds);
        assert_eq!(step(true).0, usize::from(started.is_some()));
        assert_eq!(state.lock().unwrap().install_started_at, started);

        for line in 1..=400 {
            writeln!(file, "line-{line}").unwrap();
        }
        write!(file, "cut ").unwrap();
        let (pushes, lines) = step(true);
        assert_eq!((pushes, lines.len()), (1, LOG_TAIL_LINES));
        assert_eq!((lines[0].as_str(), lines[199].as_str()), ("line-201", "line-400"));
        assert_eq!(step(true).0, 0);

        writeln!(file, "whole").unwrap();
        assert_eq!(step(true).1[199], "cut whole");

        writeln!(file, "{}\nafter", "a".repeat(MAX_LINE_BYTES as usize + 9000)).unwrap();
        let lines = step(true).1;
        assert_eq!((lines[198].len(), lines[199].as_str()), (MAX_LOG_LINE_BYTES, "after"), "an endless line is cut");

        write!(file, "\nmantle: exit 0 1798658715\nlate\n").unwrap();
        // The newline before the end line pushed one line out of the full tail.
        assert!(step(false) == (1, lines[1..].to_vec()), "nothing after the end line is the install's");
        assert_eq!(state.lock().unwrap().install_finished_at, Some(1798658715));
    }

    /// The proof that no install output can push `mantle.updates` past the frame cap: a full tail of
    /// the longest lines read, in characters JSON escapes to six bytes. The package list and
    /// error texts are left small: no install output reaches them.
    #[test]
    fn the_largest_updates_snapshot_fits_in_one_frame() {
        use crate::capabilities::test_support::{snapshot_frame_len, worst_case_text};
        let mut state = UpdatesState::default();
        for _ in 0..LOG_TAIL_LINES {
            push_log_line(&mut state.install_log, worst_case_text(MAX_LINE_BYTES as usize));
        }

        let len = snapshot_frame_len(shared::Capability::Updates, &state);

        assert!(len < shared::framing::MAX_FRAME_LEN, "{len} bytes");
        push_log_line(&mut state.install_log, "a".repeat(MAX_LOG_LINE_BYTES - 1) + "é");
        assert_eq!(state.install_log.last().map(String::len), Some(MAX_LOG_LINE_BYTES - 1), "cut before the é");
    }
}
