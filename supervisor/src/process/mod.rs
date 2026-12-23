//! Process-group lifecycle: spawn a new group leader, then reap the group with `SIGTERM`, grace,
//! and `SIGKILL`. See ADR-0018 and ADR-0026 (`process.run`, [`registry`]).
//!
//! Uses `tokio::process::Command::process_group(0)` rather than hand-rolling `setpgid`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::process::{Child, Command};

pub(crate) mod pipe;
pub mod registry;

/// Path this process re-execs to reach a worker branch of `main`: the PAM worker or the NVML query.
///
/// The magic link, not `current_exe()`, and the difference is a session that cannot be unlocked.
/// `current_exe()` *reads* the link into a pathname, and the kernel appends " (deleted)" once the
/// binary is replaced, so the spawn fails with `ENOENT`. Executing the link resolves to the inode
/// this process already pins, which Linux supports after unlinking. A `pacman -Syu` or `cargo build`
/// over a locked session would otherwise strand it behind "could not start authentication".
///
/// Not `renderer_binary_path()`'s problem: that one calls `with_file_name`, which drops the whole
/// " (deleted)" filename and rebuilds a real sibling path.
pub const SELF_EXE: &str = "/proc/self/exe";

/// Waits up to `grace`; `None` means still running. A real exit can land at the deadline, so an
/// elapsed timeout re-checks with `try_wait()`. Used after both SIGTERM and SIGKILL in
/// [`reap_process_group`].
async fn wait_or_classify(child: &mut Child, grace: Duration) -> io::Result<Option<ExitStatus>> {
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(status) => Ok(Some(status?)),
        Err(_elapsed) => child.try_wait(),
    }
}

/// Sends `signal` to `pgid`; `ESRCH` is success because the group may die before `kill(2)` lands.
pub(crate) fn signal_group_best_effort(pgid: Pid, signal: Signal) -> io::Result<()> {
    gone_is_ok(killpg(pgid, signal)).map_err(Into::into)
}

/// Maps a `kill(2)`/`killpg(2)` result so `ESRCH` (target already gone) is success.
pub(crate) fn gone_is_ok(result: Result<(), Errno>) -> Result<(), Errno> {
    match result {
        Err(Errno::ESRCH) => Ok(()),
        other => other,
    }
}

/// The 100ms grace window between SIGTERM and SIGKILL. Parameterized so tests can reap faster.
pub const DEFAULT_REAP_GRACE: Duration = Duration::from_millis(100);

/// Spawns `cmd` as a new group leader. Descendants without `setsid`/`setpgid` inherit the group,
/// letting [`reap_process_group`] clean a subtree with one `killpg`.
pub fn spawn_group_leader(cmd: impl AsRef<OsStr>, args: &[String], envs: &[(&str, OsString)]) -> io::Result<Child> {
    Command::new(cmd).args(args).envs(envs.iter().map(|(k, v)| (k, v))).process_group(0).spawn()
}

/// Spawns `cmd` fully detached: its own session, reparented to init, and never this process's to
/// wait on or signal.
///
/// [`spawn_group_leader`] leaves the program a direct child of the Supervisor, reapable by a config
/// reload; a text editor opened from the launcher should outlive the shell. So: `setsid` in the
/// child, then fork again and let the intermediate leave at once, and `init` adopts the grandchild.
/// `setsid` before the second fork stops the grandchild acquiring a controlling terminal, since only
/// a session leader can.
///
/// The three standard streams go to `/dev/null`, so it cannot scribble on the shell's own stdout.
/// `env` edits the inherited environment: `Some` sets, `None` unsets. The names and values must
/// already be validated (`shared::action::LaunchOpts`): `Command::env` panics on NUL. `cwd` is the
/// working directory, this process's own when `None`.
pub fn spawn_detached(
    cmd: &str,
    args: &[String],
    env: &[(String, Option<String>)],
    cwd: Option<&std::path::Path>,
) -> io::Result<()> {
    let mut command = Command::new(cmd);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    for (name, value) in env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: `pre_exec` runs in the forked child between `fork` and `exec`, where only the calling
    // thread exists. Every call here is async-signal-safe and on POSIX's list for that window:
    // `setsid`, `fork` and `_exit`. Nothing allocates, takes a lock, or touches Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                // The grandchild, which goes on to `exec` and is orphaned when its parent leaves.
                0 => Ok(()),
                // The intermediate. `_exit` rather than `exit`: this is a forked copy of a process
                // whose atexit handlers and buffered streams belong to the Supervisor.
                _ => libc::_exit(0),
            }
        });
    }
    // The intermediate exits at once; tokio's reaper collects it once the handle drops.
    command.spawn().map(drop)
}

/// [`spawn_group_leader`] with piped stdout/stderr for `process.run` (ADR-0026) to forward as
/// `SupervisorFrame::ProcessOutput`. Stdin is null, so a prompt fails instead of waiting forever.
pub fn spawn_group_leader_piped(cmd: &str, args: &[String]) -> io::Result<Child> {
    Command::new(cmd)
        .args(args)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// [`spawn_group_leader`] with piped stdin/stdout for the PAM worker (ADR-0381); stderr stays
/// inherited. The child is SIGKILLed when the spawning thread dies: a worker blocked inside a PAM
/// module never sees its stdin close.
///
/// The parent-death signal follows the *thread* that forked, not the process. Callers spawn from
/// tokio tasks, whose worker threads live as long as the runtime; a `spawn_blocking` thread idles
/// out after 10 s and would kill a live worker.
pub fn spawn_group_leader_stdio_piped(cmd: &str, args: &[String], envs: &[(String, String)]) -> io::Result<Child> {
    let parent = std::process::id();
    let mut command = Command::new(cmd);
    command
        .args(args)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: runs in the forked child before `exec`; `prctl`, `getppid` and `_exit` are
    // async-signal-safe and touch no Rust state.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have died before the prctl, which then never fires.
            if libc::getppid() as u32 != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Reaps `child`'s group: SIGTERM, wait `grace`, then SIGKILL. Signaling the group reaches
/// descendants in it, not just `child`.
///
/// `child` must come from [`spawn_group_leader`]: `child.id()` is the pgid only for a group leader.
///
/// Waits at most `grace` plus 2s; only D-state I/O outlasts SIGKILL that long (ADR-0018).
pub async fn reap_process_group(child: &mut Child, grace: Duration) -> io::Result<ExitStatus> {
    stop_process_group(child, Signal::SIGTERM, grace).await
}

/// [`reap_process_group`] with `signal` in place of SIGTERM. The leader leaving is not the group
/// leaving: a helper that ignored `signal` keeps the pgid, so the group is watched for the rest of
/// `grace` and killed if anything remains.
pub(crate) async fn stop_process_group(child: &mut Child, signal: Signal, grace: Duration) -> io::Result<ExitStatus> {
    let pid = child.id().ok_or_else(|| io::Error::other("child has no pid; already reaped"))?;
    let pgid = Pid::from_raw(pid as i32);

    signal_group_best_effort(pgid, signal)?;
    // A stopped member holds the signal pending until it runs again.
    signal_group_best_effort(pgid, Signal::SIGCONT)?;
    let deadline = tokio::time::Instant::now() + grace;
    let status = wait_or_classify(child, grace).await?;
    if let Some(status) = status
        && group_empties_by(pgid, deadline).await
    {
        return Ok(status);
    }

    signal_group_best_effort(pgid, Signal::SIGKILL)?;
    if let Some(status) = status {
        return Ok(status);
    }
    match wait_or_classify(child, Duration::from_secs(2)).await? {
        Some(status) => Ok(status),
        None => {
            Err(io::Error::other("process group did not exit even after SIGKILL (likely stuck in uninterruptible I/O)"))
        }
    }
}

/// Whether no process is left in `pgid` by `deadline`. A pgid is not reissued as a pid while any
/// member lives, so a reused number cannot answer for it.
async fn group_empties_by(pgid: Pid, deadline: tokio::time::Instant) -> bool {
    loop {
        if killpg(pgid, None) == Err(Errno::ESRCH) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether every pid leaves `/proc` within 10s.
#[cfg(test)]
pub(crate) async fn exited(pids: &[u32]) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists()) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

#[cfg(test)]
pub(crate) fn sh_args(script: &str) -> Vec<String> {
    vec!["-c".to_string(), script.to_string()]
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    /// A worker blocked in a PAM module ignores its stdin, so it must die with whoever spawned it.
    #[test]
    fn a_stdio_piped_child_dies_with_the_thread_that_spawned_it() {
        let pid = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let child = runtime.block_on(async { spawn_group_leader_stdio_piped("sh", &sh_args("sleep 30"), &[]) });
            child.unwrap().id().unwrap()
        })
        .join()
        .unwrap();
        let dead = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_or(true, |stat| stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !dead() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(dead(), "the child outlived the thread that spawned it");
        let _ = nix::sys::wait::waitpid(Pid::from_raw(pid as i32), None);
    }

    #[tokio::test]
    async fn reap_process_group_escalates_a_sigterm_ignoring_child_to_sigkill() {
        let mut child =
            spawn_group_leader_piped("sh", &sh_args("trap '' TERM; echo armed; sleep 5")).expect("failed to spawn");
        // A SIGTERM that beats the trap kills the shell outright, so wait for the shell to say so.
        let armed = BufReader::new(child.stdout.take().expect("stdout was piped")).lines().next_line().await;
        assert_eq!(armed.expect("reading the trap line").as_deref(), Some("armed"));

        let status = reap_process_group(&mut child, Duration::from_millis(50)).await.expect("reap failed");

        assert_eq!(status.signal(), Some(libc::SIGKILL), "expected escalation, child ignores SIGTERM");
    }

    #[tokio::test]
    async fn reap_process_group_kills_the_whole_group_not_just_the_direct_child() {
        // The child backgrounds a grandchild without `setsid`/`setpgid`, prints `$!`, then blocks
        // in `wait`; both remain real members of the same group.
        let mut child = Command::new("sh")
            .args(sh_args("sleep 30 & echo $!; wait"))
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to spawn");

        let stdout = child.stdout.take().expect("stdout was piped");
        let mut lines = BufReader::new(stdout).lines();
        let grandchild_pid: i32 = lines
            .next_line()
            .await
            .expect("reading the grandchild pid from stdout")
            .expect("child should have printed a pid line before blocking in wait")
            .trim()
            .parse()
            .expect("grandchild pid should parse as an integer");

        assert!(
            std::path::Path::new(&format!("/proc/{grandchild_pid}")).exists(),
            "grandchild should be running before the group is reaped"
        );

        reap_process_group(&mut child, Duration::from_millis(200)).await.expect("reap failed");

        assert!(
            exited(&[grandchild_pid as u32]).await,
            "grandchild (pid {grandchild_pid}) should be gone after killpg reached the whole group"
        );
    }

    #[tokio::test]
    async fn reap_process_group_kills_a_helper_that_outlives_its_leader_by_ignoring_sigterm() {
        // The helper ignores SIGTERM before printing its pid; the leader exits on it.
        let mut child =
            spawn_group_leader_piped("sh", &sh_args("(trap '' TERM; exec sh -c 'echo $$; exec sleep 30') & wait"))
                .expect("failed to spawn");
        let helper: u32 = BufReader::new(child.stdout.take().expect("stdout was piped"))
            .lines()
            .next_line()
            .await
            .expect("reading the helper pid")
            .expect("the helper prints its pid")
            .parse()
            .expect("a pid");

        let status = reap_process_group(&mut child, Duration::from_millis(200)).await.expect("reap failed");

        assert_eq!(status.signal(), Some(libc::SIGTERM), "the leader itself obeyed SIGTERM");
        assert!(exited(&[helper]).await, "the helper (pid {helper}) must not survive its leader");
    }

    #[tokio::test]
    async fn a_helper_cleaning_up_on_sigterm_gets_the_grace_before_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let (ready, cleaned) = (dir.path().join("ready"), dir.path().join("cleaned"));
        let helper = format!(
            "trap 'sleep 0.03; touch {}; exit' TERM; touch {}; while :; do sleep 0.01; done",
            cleaned.display(),
            ready.display()
        );
        let mut child = spawn_group_leader_piped("sh", &sh_args(&format!("sh -c \"{helper}\" & exec sleep 30")))
            .expect("failed to spawn");
        crate::capabilities::test_support::poll_until(|| ready.exists().then_some(())).await;

        reap_process_group(&mut child, Duration::from_secs(2)).await.expect("reap failed");

        assert!(cleaned.exists(), "the leader's exit must not cut the helper's grace short");
    }

    /// ADR-0188. The claim is that a launched program stops being ours, so the test asks the
    /// program itself: it writes its own parent's pid, and that must not be this process.
    ///
    /// `spawn_group_leader` fails this exactly, which is the bug -- a new process group is still a
    /// direct child.
    #[tokio::test]
    async fn a_detached_program_is_reparented_away_from_this_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("ppid");
        // No sleep, deliberately: whether `$PPID` is read before or after `init` adopts it, the
        // answer is a pid that is not this process -- the intermediate's, or the reaper's. Waiting
        // for the handover would make the test's timing part of what it asserts, for nothing.
        // The rename lands the pid whole; `>` alone lets the poll below read an empty file.
        let script = format!("printf %s \"$PPID\" > {0}.part && mv {0}.part {0}", out.display());
        spawn_detached("sh", &sh_args(&script), &[], None).expect("spawn");

        crate::capabilities::test_support::poll_until(|| out.exists().then_some(())).await;
        let recorded = std::fs::read_to_string(&out).expect("the detached program must have run");
        let parent: u32 = recorded.trim().parse().expect("a pid");
        assert_ne!(parent, std::process::id(), "a detached program must not be this process's child");
    }

    #[tokio::test]
    async fn a_detached_program_sees_the_env_overrides_and_not_what_they_unset() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("env");
        // HOME exists in every parent, so `false` has something real to remove.
        let script = format!(
            "printf '%s|%s' \"$MANTLE_PROBE\" \"${{HOME-unset}}\" > {0}.part && mv {0}.part {0}",
            out.display()
        );
        let env = [("MANTLE_PROBE".to_string(), Some("set".to_string())), ("HOME".to_string(), None)];
        spawn_detached("sh", &sh_args(&script), &env, None).expect("spawn");

        crate::capabilities::test_support::poll_until(|| out.exists().then_some(())).await;
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "set|unset");
    }

    // ---- SELF_EXE (ADR-0161) ----

    /// The child half of [`a_process_whose_binary_was_unlinked_can_still_spawn_itself`]. Inert
    /// unless that test asks for it by name and sets the variable, so the ordinary suite skips it
    /// rather than re-execing itself.
    ///
    /// Once stdin closes, the parent has unlinked the path this process was started from, so
    /// `/proc/self/exe` here reads `... (deleted)`. That is the state a `pacman -Syu` leaves a
    /// running shell in, and spawning through the link has to work anyway.
    #[test]
    fn self_exe_probe_child() {
        if std::env::var_os("MANTLE_SELF_EXE_CHILD").is_none() {
            return;
        }
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new()).expect("stdin closes after the unlink");
        let own = std::fs::read_link("/proc/self/exe").expect("procfs names this process's binary");
        assert!(
            own.to_string_lossy().ends_with(" (deleted)"),
            "the parent must have unlinked us first, or this proves nothing: {own:?}"
        );

        let ran = std::process::Command::new(SELF_EXE)
            .args(["--exact", "a_name_no_test_here_has"])
            .output()
            .expect("a process whose binary was unlinked must still reach itself through the link");
        assert!(ran.status.success(), "and the re-exec must run");
    }

    /// The bug end to end: unlink a running process's binary, then have it spawn itself the way
    /// [`crate::pam`] does. Before [`SELF_EXE`] this was `current_exe()`, which hands
    /// back a pathname with " (deleted)" on it, and the spawn failed with `ENOENT` while a locked
    /// session waited on it.
    ///
    /// Hard-links rather than copies: same inode, no 250MB of I/O, and unlinking the new name is
    /// what marks the child's `/proc/self/exe`.
    #[tokio::test]
    async fn a_process_whose_binary_was_unlinked_can_still_spawn_itself() {
        let exe = std::env::current_exe().expect("the test binary");
        let dir = tempfile::tempdir_in(exe.parent().expect("it lives somewhere")).expect("a dir beside it");
        let stand_in = dir.path().join("stand-in");
        std::fs::hard_link(&exe, &stand_in).expect("the same filesystem, so a link rather than a copy");

        let child = tokio::process::Command::new(&stand_in)
            .args(["--exact", "process::tests::self_exe_probe_child", "--nocapture"])
            .env("MANTLE_SELF_EXE_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the linked binary runs");

        // Unlink while it runs, which is what an upgrade does.
        std::fs::remove_file(&stand_in).expect("the name goes, the inode stays");

        let done = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
            .await
            .expect("the child must not hang")
            .expect("and must report");
        let out = format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr));
        assert!(done.status.success(), "a process whose binary was unlinked must still spawn itself: {out}");
        // A filter that matches nothing also exits zero, so the pass has to be a test that ran.
        assert!(out.contains("1 passed"), "the child must have actually run the probe: {out}");
    }

    /// The other half: this process can spawn itself through [`SELF_EXE`] at all, using the
    /// production helper. Selects no test by name, because the helper pipes stdio and a child that
    /// fills its stdout pipe with output nobody reads deadlocks. `wait_with_output` drains it.
    #[tokio::test]
    async fn the_magic_link_spawns_this_test_binary_again() {
        let child = spawn_group_leader_stdio_piped(
            SELF_EXE,
            &["--exact".to_string(), "a_name_no_test_here_has".to_string()],
            &[("MANTLE_SELF_EXE_PROBE".to_string(), "1".to_string())],
        );
        let child = child.expect("spawning /proc/self/exe must work for a live process");
        let done = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
            .await
            .expect("the re-exec must not hang")
            .expect("and must report a status");

        assert!(done.status.success(), "the re-exec ran and selected no test");
        assert!(
            String::from_utf8_lossy(&done.stdout).contains("0 passed"),
            "it was this test binary that ran again, not something else: {}",
            String::from_utf8_lossy(&done.stdout)
        );
    }
}
