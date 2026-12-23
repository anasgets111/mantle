//! One install: the package manager's root command, detached from the shell and logging to a file
//! `UpdatesState` follows.

use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use shared::state::updates::UpdatesState;
use shared::warn;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::Instant;

use super::backend::{Backend, InstallCommand, InstallStep};
use crate::capabilities::epoch_seconds;
use crate::process::registry::BoundedLines;

/// Tail length for [`UpdatesState::install_log`]. Enough to hold a failure and nearby lines; a
/// 2,000-package run belongs in a file, not a state payload reserialized on every progress line.
const LOG_TAIL_LINES: usize = 200;
/// Bytes kept of each `install_log` line, so a full tail of escaped binary output fits one frame;
/// `install.log` keeps the whole line.
const MAX_LOG_LINE_BYTES: usize = 4096;
/// Minimum gap between `install_log` pushes during an output burst (#186); start, exit, and an
/// early stdout close flush immediately so no line is lost or held past the end.
const LOG_PUSH_INTERVAL: Duration = Duration::from_millis(100);

/// Assumes `state.installing` and its progress fields were set by `UpdatesController::install`'s
/// atomic check-and-set. Runs `Backend::install_command` against the live system as root, its
/// output written to `$XDG_RUNTIME_DIR/mantle/install.log`, and follows that file line by line:
/// progress is parsed into `state` and the last [`LOG_TAIL_LINES`] lines are kept in `install_log`.
pub(super) async fn run_install(
    backend: Arc<dyn Backend>,
    state: Arc<Mutex<UpdatesState>>,
    events: UnboundedSender<()>,
) {
    let command = backend.install_command();
    let log = shared::runtime_root().map(|root| root.join("install.log"));
    let (child, output, lock) = match log.and_then(|log| spawn_logged(&command, &log)) {
        Ok(spawned) => spawned,
        Err(err) => {
            let message = format!("failed to spawn {}: {err}", command.program);
            warn!("{message}");
            let mut guard = state.lock().expect("mutex poisoned");
            guard.installing = false;
            guard.install_error = Some(message);
            drop(guard);
            let _ = events.send(());
            return;
        }
    };
    run_install_with_child(backend, state, events, child, output, lock).await;
}

/// Starts `command` writing into `log` (opened only here, `O_NOFOLLOW`; root pacman inherits the fd),
/// and GNU `tail` following it until the command is reaped. No pipe, so our exit cannot SIGPIPE it.
/// The installer inherits a lock on the log with the fd, so while it runs another install is refused;
/// the returned dup releases it once the installer is reaped, though a process it left holds the fd.
/// Each install unlinks the last log and creates its own, so such a process writes only the old one.
// ponytail: a restarted Supervisor neither knows nor shows a running install, only refuses a second,
// also while a process the installer left keeps the fd. Upgrade: record the installer's pid beside
// the log and follow it again.
// ponytail: two Supervisors installing in the same instant can race the open and the lock; the
// package manager's own lock stops the second. Upgrade: recheck the locked inode against the path.
fn spawn_logged(command: &InstallCommand, log: &Path) -> std::io::Result<(Child, Option<ChildStdout>, std::fs::File)> {
    let open = |options: &mut std::fs::OpenOptions| options.mode(0o600).custom_flags(libc::O_NOFOLLOW).open(log);
    let failed = |err: std::io::Error| std::io::Error::other(format!("cannot replace {}: {err}", log.display()));
    let last = match open(std::fs::OpenOptions::new().append(true)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        last => {
            let last = last.map_err(failed)?;
            crate::instance::take_lock(&last).map_err(still_running)?;
            std::fs::remove_file(log).map_err(failed)?;
            Some(last)
        }
    };
    let file = open(std::fs::OpenOptions::new().append(true).create_new(true)).map_err(|err| match err.kind() {
        std::io::ErrorKind::AlreadyExists => still_running(err),
        _ => failed(err),
    })?;
    crate::instance::take_lock(&file).map_err(still_running)?;
    drop(last);
    let reader = open(std::fs::OpenOptions::new().read(true)).map_err(failed)?;
    let lock = file.try_clone()?;
    let mut installer = Command::new(&command.program);
    installer.args(&command.arguments).process_group(0).stdin(Stdio::null()).stdout(file.try_clone()?).stderr(file);
    let child = installer.spawn()?;
    let pid = format!("--pid={}", child.id().unwrap_or_default());
    // Without a reader the install still runs, so it is still tracked to its exit.
    let tail = Command::new("tail").args(["-c", "+1", "-f", &pid]).stdin(reader).stdout(Stdio::piped()).spawn();
    let tail = tail.map_err(|err| warn!("cannot follow {}: {err}; install_log stays empty", log.display()));
    Ok((child, tail.ok().and_then(|mut tail| tail.stdout.take()), lock))
}

fn still_running(why: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!("an update started before the shell restarted is still running ({why})"))
}

/// Testable loop over the followed log for [`run_install`]. Coalesces output bursts to at most one
/// wake per [`LOG_PUSH_INTERVAL`] (#186) while flushing immediately on the leading line, an early
/// EOF while the installer still runs, and at completion.
async fn run_install_with_child(
    backend: Arc<dyn Backend>,
    state: Arc<Mutex<UpdatesState>>,
    events: UnboundedSender<()>,
    mut child: tokio::process::Child,
    output: Option<ChildStdout>,
    lock: std::fs::File,
) {
    let child_done = std::sync::atomic::AtomicBool::new(false);
    let wait = async {
        let status = child.wait().await;
        child_done.store(true, std::sync::atomic::Ordering::Release);
        status
    };
    let read = async {
        let Some(output) = output else { return };
        let mut lines = BoundedLines::new(output, "install log".into());
        let mut progress = InstallStep::default();
        let mut last_push: Option<Instant> = None;
        let mut dirty = false;
        let flush = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(flush);
        loop {
            tokio::select! {
                biased;
                next = lines.next_line() => match next {
                    Ok(Some(line)) => {
                        let stepped = backend.parse_install_step(&mut progress, &line);
                        let mut guard = state.lock().expect("mutex poisoned");
                        push_log_line(&mut guard.install_log, line);
                        if stepped {
                            guard.install_current_step = progress.current;
                            guard.install_total_steps = progress.total;
                            guard.install_current_package = progress.package.clone();
                        }
                        drop(guard);
                        // Every line (not only progress) marks dirty so non-progress phases such as
                        // download headers still reach config, coalesced to `LOG_PUSH_INTERVAL`.
                        let now = Instant::now();
                        match last_push {
                            Some(at) if now.saturating_duration_since(at) < LOG_PUSH_INTERVAL => {
                                if !dirty {
                                    flush.as_mut().reset(at + LOG_PUSH_INTERVAL);
                                    dirty = true;
                                }
                            }
                            _ => {
                                last_push = Some(now);
                                dirty = false;
                                let _ = events.send(());
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                },
                () = &mut flush, if dirty => {
                    last_push = Some(Instant::now());
                    dirty = false;
                    let _ = events.send(());
                }
            }
        }
        // If stdout closed while the installer is still running, flush buffered lines now instead of
        // holding them until exit; when the installer already exited, the completion push sends them.
        if dirty && !child_done.load(std::sync::atomic::Ordering::Acquire) {
            let _ = events.send(());
        }
    };
    // Reap while reading: `tail --pid` takes an unreaped installer for a live one.
    let (status, ()) = tokio::join!(wait, read);
    // Before `installing` falls, so an install asked for on that push is not refused.
    if status.is_ok()
        && let Err(err) = crate::instance::release_lock(&lock)
    {
        warn!("cannot release the install log's lock: {err}");
    }
    let mut guard = state.lock().expect("mutex poisoned");
    guard.installing = false;
    guard.install_finished_at = Some(epoch_seconds(SystemTime::now()));
    match status {
        // `None` means the process was killed by a signal.
        Ok(status) => {
            if !status.success() {
                warn!("install exited with {status}: {}", guard.install_log.last().map_or("", String::as_str));
            }
            guard.install_exit_code = status.code();
        }
        Err(err) => guard.install_error = Some(format!("failed to wait on the install command: {err}")),
    }
    drop(guard);
    let _ = events.send(());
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
    use crate::capabilities::updates::controller::tests::StubBackend;
    use crate::process;

    /// A fake installer running `script`, logged under a fresh tempdir.
    fn installer(script: &str) -> (Child, Option<ChildStdout>, std::fs::File) {
        let log = tempfile::tempdir().unwrap().keep().join("install.log");
        spawn_logged(&InstallCommand { program: "sh".into(), arguments: process::sh_args(script) }, &log).unwrap()
    }

    #[tokio::test]
    async fn an_installer_outlives_its_reader_and_its_whole_output_lands_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let (log, go) = (dir.path().join("install.log"), dir.path().join("go"));
        // Waits, within a bound, for the test to drop its reader, then writes on.
        let script = format!(
            "echo first; i=0; while [ ! -e '{}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; \
             i=0; while [ $i -lt 2000 ]; do echo line$i; i=$((i+1)); done",
            go.display()
        );
        let command = InstallCommand { program: "sh".into(), arguments: process::sh_args(&script) };
        let (mut child, output, _lock) = spawn_logged(&command, &log).unwrap();
        let mut lines = BoundedLines::new(output.unwrap(), "test".into());
        assert_eq!(within(lines.next_line()).await.unwrap().as_deref(), Some("first"));
        // The Supervisor exits, restarts or crashes.
        drop(lines);
        std::fs::write(&go, "").unwrap();

        assert_eq!(within(child.wait()).await.unwrap().code(), Some(0), "the installer died with its reader");
        let written = std::fs::read_to_string(&log).unwrap();
        assert_eq!(written.lines().count(), 2001);
        assert_eq!(written.lines().last(), Some("line1999"));
    }

    #[tokio::test]
    async fn a_symlink_planted_at_the_install_log_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (log, target) = (dir.path().join("install.log"), dir.path().join("target"));
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &log).unwrap();

        let command = InstallCommand { program: "true".into(), arguments: vec![] };
        let refused = spawn_logged(&command, &log).unwrap_err().to_string();
        assert!(refused.starts_with("cannot replace"), "not taken for a running install: {refused}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[tokio::test]
    async fn run_install_with_child_logs_both_streams() {
        let state = Arc::new(Mutex::new(UpdatesState::default()));
        let (child, output, lock) = installer(
            "echo ':: Synchronizing package databases...'; echo 'error: target not found' 1>&2; echo '(1/1) upgrading nss'; exit 0",
        );

        let (events_tx, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        run_install_with_child(Arc::new(StubBackend), Arc::clone(&state), events_tx, child, output, lock).await;

        let log = state.lock().unwrap().install_log.clone();
        assert!(log.contains(&":: Synchronizing package databases...".to_string()), "{log:?}");
        assert!(log.contains(&"(1/1) upgrading nss".to_string()), "{log:?}");
        assert!(
            log.contains(&"error: target not found".to_string()),
            "stderr is where a package manager says why it failed, so it has to be in the tail by \
             the time the install is reported finished: {log:?}"
        );
    }

    #[tokio::test]
    async fn pacman_piped_install_counts_packages_and_resets_between_runs() {
        use crate::capabilities::updates::pacman::PacmanBackend;

        let backend = Arc::new(PacmanBackend::new(None));
        // Reconstructed from pacman's C-locale summary and package-operation callbacks.
        for (transcript, expected, exit_code) in [
            ("Packages (2) a-1 b-1\n(1/2) upgrading a\nupgrading a...\n", (1, 2, "a"), 0),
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
            backend.install_command();
            let state = Arc::new(Mutex::new(UpdatesState::default()));
            let (child, output, lock) = installer(&format!(
                "cat <<'PACMAN'
{transcript}PACMAN
exit {exit_code}"
            ));
            let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
            run_install_with_child(backend.clone(), state.clone(), events_tx, child, output, lock).await;
            let snapshot = state.lock().unwrap().clone();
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
            let mut signals = 0;
            while events_rx.try_recv().is_ok() {
                signals += 1;
            }
            let lines = transcript.lines().count();
            if lines == 0 {
                assert_eq!(signals, 1, "empty output still pushes completion");
            } else {
                assert!((2..=lines + 1).contains(&signals), "lines={lines} signals={signals}");
            }
        }
    }

    /// #186: a burst of install output coalesces to bounded pushes while preserving the whole tail,
    /// and buffered lines flush within `LOG_PUSH_INTERVAL` even while the installer stays silent.
    #[tokio::test]
    async fn a_burst_of_install_log_lines_coalesces_pushes_and_flushes_the_tail() {
        let state = Arc::new(Mutex::new(UpdatesState { installing: true, ..UpdatesState::default() }));
        let (child, output, lock) =
            installer("i=1; while [ $i -le 400 ]; do echo \"line-$i\"; i=$((i+1)); done; exit 0");
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        within(run_install_with_child(Arc::new(StubBackend), Arc::clone(&state), events_tx, child, output, lock)).await;

        let snapshot = state.lock().unwrap().clone();
        assert!(!snapshot.installing);
        assert_eq!(snapshot.install_exit_code, Some(0));
        assert_eq!(snapshot.install_log.len(), LOG_TAIL_LINES);
        assert_eq!(snapshot.install_log.first().map(String::as_str), Some("line-201"));
        assert_eq!(snapshot.install_log.last().map(String::as_str), Some("line-400"));
        let mut signals = 0;
        while events_rx.try_recv().is_ok() {
            signals += 1;
        }
        assert!((2..=10).contains(&signals), "400-line burst should coalesce to bounded pushes, got {signals}");

        // Lines buffered after the leading push flush while the installer is still running and quiet.
        // Gate `second` until after the leading wake is received so this can only pass if the
        // `LOG_PUSH_INTERVAL` timer itself fires a fresh wake.
        let dir = tempfile::tempdir().unwrap();
        let (go_second, go_exit) = (dir.path().join("go_second"), dir.path().join("go_exit"));
        let wait_file = |path: &Path| {
            format!("i=0; while [ ! -e '{}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done", path.display())
        };
        let script = format!("echo first; {}; echo second; {}; echo third", wait_file(&go_second), wait_file(&go_exit));
        let state = Arc::new(Mutex::new(UpdatesState { installing: true, ..UpdatesState::default() }));
        let (child, output, lock) = installer(&script);
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_install_with_child(
            Arc::new(StubBackend),
            Arc::clone(&state),
            events_tx,
            child,
            output,
            lock,
        ));

        within(events_rx.recv()).await.expect("leading line wakes immediately");
        assert_eq!(state.lock().unwrap().install_log, ["first"]);
        assert!(events_rx.try_recv().is_err(), "no extra wake before second line");

        std::fs::write(&go_second, "").unwrap();
        within(async {
            loop {
                events_rx.recv().await.expect("timer flushed buffered line");
                let snap = state.lock().unwrap().clone();
                if snap.install_log.as_slice() == ["first", "second"] {
                    assert!(snap.installing, "buffered line flushed before installer exited");
                    break;
                }
            }
        })
        .await;

        std::fs::write(&go_exit, "").unwrap();
        within(task).await.unwrap();
        let final_snap = state.lock().unwrap().clone();
        assert!(!final_snap.installing);
        assert_eq!(final_snap.install_log, ["first", "second", "third"]);
        assert!(events_rx.try_recv().is_ok(), "completion flushed the final tail");
    }

    #[tokio::test]
    async fn a_second_install_is_refused_while_the_first_still_writes_the_log() {
        // The Supervisor restarted mid-install, so nothing but the log knows the first still runs.
        let dir = tempfile::tempdir().unwrap();
        let (log, go) = (dir.path().join("install.log"), dir.path().join("go"));
        let sh = |script: String| InstallCommand { program: "sh".into(), arguments: process::sh_args(&script) };
        let first = format!(
            "echo first; i=0; while [ ! -e '{}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done; echo last",
            go.display()
        );
        let (mut first, _output, _) = spawn_logged(&sh(first), &log).unwrap();
        poll_until(|| std::fs::read_to_string(&log).ok().filter(|text| text == "first\n")).await;

        let refused = spawn_logged(&sh("echo second".into()), &log);
        assert!(refused.unwrap_err().to_string().contains("still running"));
        std::fs::write(&go, "").unwrap();
        within(first.wait()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "first\nlast\n", "the first install's log is whole");

        let (mut next, _output, _) = spawn_logged(&sh("echo next".into()), &log).unwrap();
        within(next.wait()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "next\n", "a finished install's log is replaced");
    }

    #[tokio::test]
    async fn a_process_the_installer_leaves_running_neither_refuses_nor_writes_into_the_next_install() {
        let dir = tempfile::tempdir().unwrap();
        let (log, go, wrote) = (dir.path().join("install.log"), dir.path().join("go"), dir.path().join("wrote"));
        let sh = |script: String| InstallCommand { program: "sh".into(), arguments: process::sh_args(&script) };
        let wait = |path: &Path| {
            format!("i=0; while [ ! -e '{}' ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done", path.display())
        };
        // A build daemon: it keeps the installer's stdout, and so the locked log, after the installer exits.
        let daemon = format!("({}; echo late; touch '{}') & echo started", wait(&go), wrote.display());
        let (child, output, lock) = spawn_logged(&sh(daemon), &log).unwrap();
        let state = || Arc::new(Mutex::new(UpdatesState::default()));
        let (events_tx, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        // `tail --pid` stops with the installer, so the read ends while the daemon still runs.
        within(run_install_with_child(Arc::new(StubBackend), state(), events_tx.clone(), child, output, lock)).await;

        let next = format!("echo next; {}; echo done", wait(&wrote));
        let (child, output, lock) = spawn_logged(&sh(next), &log).expect("the daemon kept the install lock");
        std::fs::write(&go, "").unwrap();
        let state = state();
        within(run_install_with_child(Arc::new(StubBackend), Arc::clone(&state), events_tx, child, output, lock)).await;
        assert!(wrote.exists(), "the daemon wrote before the next install ended");
        assert_eq!(
            state.lock().unwrap().install_log,
            ["next", "done"],
            "the daemon's late line is not the next install's"
        );
    }

    /// The proof that no install output can push `mantle.updates` past the frame cap: a full tail of
    /// `BoundedLines`' longest lines, in characters JSON escapes to six bytes. The package list and
    /// error texts are left small: no install output reaches them.
    #[test]
    fn the_largest_updates_snapshot_fits_in_one_frame() {
        use crate::capabilities::test_support::{snapshot_frame_len, worst_case_text};
        let mut state = UpdatesState::default();
        for _ in 0..LOG_TAIL_LINES {
            push_log_line(&mut state.install_log, worst_case_text(64 * 1024));
        }

        let len = snapshot_frame_len(shared::Capability::Updates, &state);

        assert!(len < shared::framing::MAX_FRAME_LEN, "{len} bytes");
        push_log_line(&mut state.install_log, "a".repeat(MAX_LOG_LINE_BYTES - 1) + "é");
        assert_eq!(state.install_log.last().map(String::len), Some(MAX_LOG_LINE_BYTES - 1), "cut before the é");
    }

    #[test]
    fn the_install_log_drops_the_oldest_line_once_it_is_full() {
        let mut log: Vec<String> = Vec::new();
        for index in 0..(LOG_TAIL_LINES + 5) {
            push_log_line(&mut log, index.to_string());
        }

        assert_eq!(log.len(), LOG_TAIL_LINES);
        assert_eq!(log.first().map(String::as_str), Some("5"), "the oldest five are the ones gone");
        assert_eq!(log.last().map(String::as_str), Some((LOG_TAIL_LINES + 4).to_string().as_str()));
    }
}
