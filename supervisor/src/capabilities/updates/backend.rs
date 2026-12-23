//! Package manager abstraction for `mantle.updates` (ADR-0134).
//!
//! Separates `controller.rs` scheduling/state from package-manager execution, parsing, and reboot
//! requirements.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use shared::state::updates::UpdateCandidate;
use shared::warn;

/// One successful check. `aur_error` means the AUR half failed; `packages` still holds the repos'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub packages: Vec<UpdateCandidate>,
    pub aur_error: Option<String>,
}

/// Install progress: which package of how many. The controller keeps one per run and each backend
/// advances it from the run's output lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallStep {
    pub current: u32,
    pub total: u32,
    pub package: String,
}

/// Privileged upgrade command. Backends use `pkexec`, routing the prompt to Mantle's polkit agent
/// (`capabilities::polkit`) instead of a terminal.
pub struct InstallCommand {
    pub program: String,
    pub arguments: Vec<String>,
}

/// Package-manager backend. `Send + Sync + 'static` is required because the controller shares it
/// with a spawned task.
pub trait Backend: Send + Sync + 'static {
    /// Manager name in `UpdatesState::package_manager`, e.g. lowercase command name `"pacman"`.
    fn name(&self) -> &'static str;

    /// Blocking outdated-package check; it syncs repo databases over the network. The caller runs
    /// it in `tokio::task::spawn_blocking`; no async runtime is assumed here. It must return: the
    /// caller waits with no timeout, so every command it runs needs a limit.
    ///
    /// Must not modify the real system: a wrong answer is a badge error; side effects can leave a
    /// half-upgraded machine.
    fn check(&self) -> Result<CheckReport, String>;

    /// The command that performs the real upgrade.
    fn install_command(&self) -> InstallCommand;

    /// Advances the run's `progress` from one [`Backend::install_command`] output line; true when
    /// it reached a new step to publish.
    fn parse_install_step(&self, progress: &mut InstallStep, line: &str) -> bool;

    /// The AUR helper this backend would install through, if it has one (ADR-0250).
    fn aur_helper(&self) -> Option<&'static str> {
        None
    }

    /// Applies `configure`'s `aur`, returning the `aur_error` it leaves.
    fn set_aur(&self, _enabled: bool) -> Option<String> {
        None
    }
}

/// Package manager that owns `/`, or `None`. Fedora and Debian package `pacman`, Fedora `apt` and
/// Debian `dnf` for building chroots, so pacman and apt count only with packages in their own db.
pub fn detect() -> Option<Box<dyn Backend>> {
    let pacman_db = PathBuf::from("/var/lib/pacman");
    if on_path("pacman") && std::fs::read_dir(pacman_db.join("local")).is_ok_and(|mut dir| dir.next().is_some()) {
        return Some(Box::new(super::pacman::PacmanBackend::new(super::pacman::aur::detect_helper())));
    }
    if on_path("apt-get") && std::fs::metadata("/var/lib/dpkg/status").is_ok_and(|status| status.len() > 0) {
        return Some(Box::<super::apt::AptBackend>::default());
    }
    if on_path("dnf") {
        return Some(Box::new(super::dnf::DnfBackend));
    }
    None
}

/// Longest one package-manager command may run. A hung mirror or stuck db lock gets its whole
/// process group killed instead of leaving a blocked thread and child behind.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// From SIGTERM to SIGKILL for a command past its limit. `fakeroot` ends its `faked` daemon, which
/// is in a group of its own, only when it gets to run its exit trap.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Stdout of `command` in the C locale with no stdin. `failed` judges the exit code against
/// stderr; the stderr of a success is logged as warnings.
pub(super) fn run(command: &mut Command, failed: fn(Option<i32>, &str) -> bool) -> Result<String, String> {
    run_for(command.stdin(Stdio::null()), failed, RUN_TIMEOUT)
}

/// [`run`] with the caller's stdin and time limit.
pub(super) fn run_for(
    command: &mut Command,
    failed: fn(Option<i32>, &str) -> bool,
    limit: Duration,
) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|err| format!("failed to run {program}: {err}"))?;
    let group = nix::unistd::Pid::from_raw(child.id() as i32);
    let (finished, watchdog) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let timed_out = watchdog.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout);
        if timed_out {
            use nix::sys::signal::{Signal, killpg};
            let _ = killpg(group, Signal::SIGTERM);
            let _ = watchdog.recv_timeout(KILL_GRACE);
            let _ = killpg(group, Signal::SIGKILL);
        }
        timed_out
    });
    let output = child.wait_with_output().map_err(|err| format!("failed to run {program}: {err}"))?;
    drop(finished);
    if watchdog.join().unwrap_or(false) {
        return Err(format!("{program} timed out after {}s", limit.as_secs()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if failed(output.status.code(), &stderr) {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("{program} exited with {}", output.status)
        } else {
            format!("{program} failed: {detail}")
        });
    }
    for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
        warn!("{line}");
    }
    Ok(String::from_utf8_lossy_owned(output.stdout))
}

/// Where a check syncs `manager`'s lists: `~/.cache/mantle/<manager>`. On disk because Arch's are
/// 10 MB, and kept across logins so an unchanged list is not downloaded again.
pub fn private_lists(manager: &str) -> Result<PathBuf, String> {
    let cache = shared::xdg_dir("XDG_CACHE_HOME", ".cache");
    Ok(cache.ok_or("neither XDG_CACHE_HOME nor HOME is set")?.join("mantle").join(manager))
}

/// [`run`]'s `failed` for a manager whose every non-zero exit is a failure.
pub(super) fn nonzero(code: Option<i32>, _stderr: &str) -> bool {
    code != Some(0)
}

/// Whether `program` is a file in this process's `PATH`; avoids spawning a shell during capability
/// startup.
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| program_is_in(&path, program))
}

/// [`on_path`] against an explicit `PATH`, so tests avoid mutating the process environment.
pub(super) fn program_is_in(path: &std::ffi::OsStr, program: &str) -> bool {
    std::env::split_paths(path).any(|directory| directory.join(program).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hung_command_and_its_children_are_killed_at_the_limit() {
        let start = std::time::Instant::now();
        let result = run_for(Command::new("sh").args(["-c", "sleep 30 & wait"]), nonzero, Duration::from_millis(200));
        assert!(result.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_command_past_its_limit_cleans_up_before_it_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("trap 'touch {}/cleaned; exit' TERM; sleep 30 & wait", dir.path().display());
        let result = run_for(Command::new("sh").args(["-c", &script]), nonzero, Duration::from_millis(200));
        assert!(result.unwrap_err().contains("timed out"));
        assert!(dir.path().join("cleaned").exists());
    }

    #[test]
    fn a_nonzero_exit_fails_with_its_stderr_and_a_zero_one_returns_stdout() {
        let script = |code| format!("echo out; echo err >&2; exit {code}");
        let failed = run_for(Command::new("sh").args(["-c", &script(3)]), nonzero, Duration::from_secs(5));
        assert!(failed.unwrap_err().contains("failed: err"));
        let ran = run_for(Command::new("sh").args(["-c", &script(0)]), nonzero, Duration::from_secs(5));
        assert_eq!(ran.unwrap(), "out\n");
    }

    #[test]
    fn program_is_in_wants_a_file_on_some_path_entry() {
        let empty = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        std::fs::write(real.path().join("fake-manager"), "").unwrap();
        // `PATH` entries must hold files, not a directory named like the program.
        std::fs::create_dir(real.path().join("pacman")).unwrap();
        let path = std::env::join_paths([empty.path(), real.path()]).unwrap();

        assert!(program_is_in(&path, "fake-manager"), "found in the second of several entries");
        assert!(!program_is_in(&path, "some-other-manager"));
        assert!(!program_is_in(&path, "pacman"), "a directory is not a program");
        assert!(!program_is_in(std::ffi::OsStr::new(""), "pacman"), "an empty path finds nothing");
        // `on_path` reads this process's `PATH`, which holds a shell wherever the tests run.
        assert!(on_path("sh"));
        assert!(!on_path("mantle-no-such-manager"));
    }
}
