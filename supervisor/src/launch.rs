//! How `mantle` starts itself again: `-d` in a session of its own, and a re-exec onto the installed
//! binary after a protocol mismatch (#104) or a panic ([`crate::crash`]).

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use shared::error;

use crate::instance;

/// Starts `command`'s child in its own session, which also leads its own group. For a child the Supervisor
/// keeps, it says the child outlives the shell: [`crate::crash`] spares it.
pub(crate) fn in_new_session(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: runs in the forked child where only this thread exists; `setsid` is async-signal-safe
    // and touches no Rust state.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
}

/// Closes every fd above stderr on `command`'s exec, the instance lock and D-Bus sockets included. A
/// launcher's stray fds (a held `flock`, say) would otherwise live as long as the shell and its Renderer.
fn without_inherited_fds(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `close_range` is async-signal-safe and touches no Rust state. An old kernel without it
    // just keeps the fds.
    unsafe {
        command.pre_exec(|| {
            libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC);
            Ok(())
        })
    };
}

/// Set on the `mantle` a protocol mismatch re-executes (#104): the protocol of the Supervisor that
/// did, so the next one can tell whether the exec changed anything.
pub(crate) const REEXEC_ENV: &str = "MANTLE_REEXEC_FROM";

/// After an exit on `code`, the command that runs the `mantle` installed at `exe` in this process's
/// place with the start's `argv`, `argv[0]` included, and `stdio`: only for a Renderer refused for its protocol, and not
/// when `reexec_from` names this Supervisor's own, as then the exec changed nothing and another would
/// loop. A cold start: the next Supervisor retakes the session lock from its marker (ADR-0060).
pub(crate) fn reexec_command(
    code: i32,
    exe: Result<&Path, &std::io::Error>,
    argv: impl IntoIterator<Item = std::ffi::OsString>,
    reexec_from: Option<u32>,
    detached: bool,
    stdio: [std::os::fd::OwnedFd; 2],
) -> Option<std::process::Command> {
    if code != shared::EXIT_PROTOCOL_MISMATCH {
        return None;
    }
    if reexec_from == Some(shared::PROTOCOL_VERSION) {
        error!(
            "the installed renderer still speaks another protocol after a re-exec; start mantle once the upgrade finishes"
        );
        return None;
    }
    let exe = exe.inspect_err(|err| error!("cannot find mantle to re-execute: {err}; start it again")).ok()?;
    let mut command = same_start(exe, argv, detached, stdio);
    command.env(REEXEC_ENV, shared::PROTOCOL_VERSION.to_string());
    Some(command)
}

/// `exe` without the mark `/proc/self/exe` carries once the file was replaced, so a reinstalled one is found.
pub(crate) fn undeleted(exe: &Path) -> std::path::PathBuf {
    exe.to_str().and_then(|exe| exe.strip_suffix(" (deleted)")).map_or_else(|| exe.into(), Into::into)
}

/// The command that runs `exe` the way this process was started: `argv`, `argv[0]` included, and `stdio`.
pub(crate) fn same_start(
    exe: &Path,
    argv: impl IntoIterator<Item = std::ffi::OsString>,
    detached: bool,
    [stdout, stderr]: [std::os::fd::OwnedFd; 2],
) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    let mut argv = argv.into_iter();
    // As launched, so a `/proc/<pid>/cmdline` matcher still finds it.
    if let Some(arg0) = argv.next() {
        std::os::unix::process::CommandExt::arg0(&mut command, arg0);
    }
    command.args(argv).stdout(stdout).stderr(stderr);
    if detached {
        command.env(DETACHED_ENV, "1");
    }
    without_inherited_fds(&mut command);
    command
}

/// Replaces this process with `command`; returns only if that failed, which it reports to stderr and to
/// `log`. Call it once [`crate::log::Tees::finish`] has put the start's own stderr back.
pub(crate) fn exec(command: &mut std::process::Command, log: Option<&Path>) {
    let err = std::os::unix::process::CommandExt::exec(command);
    let report = || error!("could not execute {}: {err}; start mantle again", command.get_program().display());
    report();
    // Best effort: what the caller does next matters more than the line.
    if let Some(log) = log
        && let Ok(log) = std::fs::File::options().append(true).open(log)
        && nix::unistd::dup2_stderr(&log).is_ok()
    {
        report();
    }
}

/// Set by [`detach_self`] on its child only, so `started` can say "(detached)" without guessing
/// from session leadership, which `setsid`, systemd and a TTY login all share.
pub(crate) const DETACHED_ENV: &str = "MANTLE_DETACHED_CHILD";

/// Whether `value` is the marker [`detach_self`] sets.
pub(crate) fn is_detach_marker(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Reads and removes the marker `name`, so nothing the Supervisor spawns inherits it.
pub(crate) fn take_marker(name: &str) -> Option<std::ffi::OsString> {
    let value = std::env::var_os(name);
    // SAFETY: first thing in `main`, before any thread exists.
    unsafe { std::env::remove_var(name) };
    value
}

/// `mantle -d`: re-exec in a new session and return once it holds its instance, so the terminal
/// gets its prompt back and `mantle log -f` finds it.
///
/// One `setsid`, not [`crate::process::spawn_detached`]'s double fork: that orphans a grandchild while the
/// Supervisor lives on, whereas this child is the Supervisor. `/dev/null` for all three streams
/// leaves `log::capture` a descriptor with nothing to preserve, so a detached shell writes its log
/// without a drain thread behind it (ADR-0199).
pub(crate) fn detach_self(root: &Path) -> Result<(), Box<dyn Error>> {
    let mut command = in_own_scope(&std::env::current_exe()?, std::env::var_os("XDG_RUNTIME_DIR"));
    command
        .env(DETACHED_ENV, "1")
        .args(std::env::args().skip(1).filter(|arg| arg != "-d" && arg != "--detach"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    in_new_session(&mut command);
    without_inherited_fds(&mut command);
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    // The log too: it lands after the lock, and until then `mantle log` would pick another shell.
    while !instance::list(root).iter().any(|i| i.pid == child.id() && i.live && i.has_log) {
        let exited = child.try_wait()?;
        if exited.is_some() || std::time::Instant::now() > deadline {
            let why = exited.map_or("still starting after 5s".to_string(), |status| status.to_string());
            return Err(format!("the detached shell did not start ({why}); run `mantle` without -d to see why").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("{}", child.id());
    Ok(())
}

/// The command that runs `exe`, through `systemd-run --scope` when a systemd user manager runs
/// (its socket under `runtime_dir`). `setsid` leaves the shell in its launcher's cgroup, so stopping
/// that unit, such as a terminal app closing, killed the shell with it; the scope gives it its own.
/// `systemd-run` execs `exe` in place, so the child's pid stays the Supervisor's.
fn in_own_scope(exe: &Path, runtime_dir: Option<std::ffi::OsString>) -> std::process::Command {
    if !runtime_dir.is_some_and(|dir| Path::new(&dir).join("systemd/private").exists()) {
        return std::process::Command::new(exe);
    }
    let mut command = std::process::Command::new("systemd-run");
    command.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(exe);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_protocol_mismatch_re_executes_the_installed_mantle_once() {
        use std::os::fd::{AsRawFd, OwnedFd};
        let dir = tempfile::tempdir().unwrap();
        // Not CLOEXEC, like a launcher's flock: the exec must still close it.
        let leaked = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        nix::fcntl::fcntl(&leaked, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty())).unwrap();
        let exe = crate::capabilities::test_support::fake_program(
            dir.path(),
            "mantle",
            &format!(
                r#"(: >&{}) 2>/dev/null && echo leaked; echo "$MANTLE_REEXEC_FROM ${{MANTLE_DETACHED_CHILD:-attached}}"; echo err >&2"#,
                leaked.as_raw_fd()
            ),
        );
        let stdio = |name: &str| -> [OwnedFd; 2] {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            [file.try_clone().unwrap().into(), file.into()]
        };
        let args = || ["mantle", "-c", "/cfg"].map(std::ffi::OsString::from);
        let mismatch = shared::EXIT_PROTOCOL_MISMATCH;
        let command = |code, reexec_from, detached, name| {
            reexec_command(code, Ok(Path::new(&exe)), args(), reexec_from, detached, stdio(name))
        };
        let run = |reexec_from, detached, name| {
            assert!(command(mismatch, reexec_from, detached, name).unwrap().status().unwrap().success());
            std::fs::read_to_string(dir.path().join(name)).unwrap()
        };
        let protocol = shared::PROTOCOL_VERSION;
        // The first exec, and one by a Supervisor whose own exec changed its protocol, both pass on
        // argv, the start's stdio and this protocol.
        assert_eq!(run(None, false, "first"), format!("{protocol} attached\nerr\n"));
        assert_eq!(run(Some(protocol + 1), true, "detached"), format!("{protocol} 1\nerr\n"));
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        assert_eq!(argv, "mantle -c /cfg\nmantle -c /cfg\n");
        // A Supervisor started by one on its own protocol is the installed one already, and every
        // other stop, a `mantle stop` included, stays a stop.
        assert!(command(mismatch, Some(protocol), false, "again").is_none());
        assert!(command(0, None, false, "stop").is_none());
        // `argv[0]` as launched, which a `#!` script cannot see.
        let argv = ["launched-as", "-c", "echo \"$0\""].map(std::ffi::OsString::from);
        let sh = reexec_command(mismatch, Ok(Path::new("/bin/sh")), argv, None, false, stdio("arg0"));
        assert!(sh.unwrap().status().unwrap().success());
        assert_eq!(std::fs::read_to_string(dir.path().join("arg0")).unwrap(), "launched-as\n");
    }

    #[test]
    fn a_detached_shell_runs_in_its_own_scope_only_under_a_user_manager() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new("/usr/bin/mantle");
        let program = |command: std::process::Command| {
            let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
            (command.get_program().to_owned(), args)
        };
        assert_eq!(program(in_own_scope(exe, None)), (exe.into(), vec![]));
        assert_eq!(program(in_own_scope(exe, Some(dir.path().into()))), (exe.into(), vec![]));
        std::fs::create_dir(dir.path().join("systemd")).unwrap();
        std::fs::write(dir.path().join("systemd/private"), "").unwrap();
        let scoped = ["--user", "--scope", "--quiet", "--collect", "--", "/usr/bin/mantle"].map(Into::into);
        assert_eq!(program(in_own_scope(exe, Some(dir.path().into()))), ("systemd-run".into(), scoped.to_vec()));
    }
}
