//! Coming back after a panic: the Supervisor re-executes itself in place, under the same pid, and the new
//! image ends what the old one left running. The release profile aborts on a panic, so nothing in the old
//! image can be saved.
//!
//! The lock needs no help here. Its marker is written when a lock is asked for and removed only once the
//! compositor confirmed the unlock or nothing was locked (ADR-0060), so whenever a panic comes, the next
//! Supervisor retakes a lock the compositor may hold.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, Signal, raise};
use nix::time::{ClockId, clock_gettime};
use nix::unistd::Pid;
use shared::{error, notice};
use tokio::sync::oneshot;

use crate::generation::{RENDERER_BINARY, RESTART_COOLDOWN, RESTART_LIMIT, RESTART_WINDOW};
use crate::log::Tees;
use crate::process::{SELF_EXE, end_groups, within};
use crate::{instance, launch, termination};

/// Set on the `mantle` a panic re-executes: [`Restarted`], with the pid it is for.
pub(crate) const PANICS_ENV: &str = "MANTLE_PANICS";

/// What an inherited program gets between SIGTERM and SIGKILL, as a `session_process` does at shutdown.
const INHERITED_GRACE: Duration = Duration::from_secs(5);

const OFF: u8 = 0;
const ARMED: u8 = 1;
const RESTARTING: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(OFF);
/// Panics in a row so far, each within [`RESTART_WINDOW`] of its start.
static PANICS: AtomicU32 = AtomicU32::new(0);
/// The running shell's log, once it has one.
pub(crate) static LOG: OnceLock<(Tees, PathBuf)> = OnceLock::new();
/// Whether a panic restarted this Supervisor, and what starts it again.
static RESTART: OnceLock<(bool, Box<dyn Fn() + Send + Sync>)> = OnceLock::new();

/// What one image tells the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Restarted {
    panics: u32,
    /// When the first image started, in clock ticks since boot like `/proc/PID/stat`. An exec keeps the
    /// process's own start time, which is the launcher's.
    since: u64,
}

impl Restarted {
    /// `None` unless this very process wrote it before its exec: one set by hand must not end anything.
    pub(crate) fn parse(marker: &OsStr, pid: u32) -> Option<Self> {
        let mut fields = marker.to_str()?.split(':').map(str::parse::<u64>);
        let mut next = || fields.next()?.ok();
        let (panics, for_pid, since) = (next()?, next()?, next()?);
        (for_pid == u64::from(pid)).then_some(Self { panics: panics.try_into().ok()?, since })
    }

    fn marker(self, pid: u32) -> String {
        format!("{}:{pid}:{}", self.panics, self.since)
    }
}

fn ticks_since_boot() -> u64 {
    // SAFETY: plain FFI.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    clock_gettime(ClockId::CLOCK_BOOTTIME).map_or(u64::MAX, |now| (Duration::from(now).as_secs_f64() * hz) as u64)
}

/// From here a panic on any thread executes `command(exe)`, once the hook already installed has logged it.
///
/// The other threads keep running until the exec ends them, so the allocator and every lock this thread
/// does not hold stay usable. Armed only by a running shell: the other commands, the workers and the tests
/// keep the plain hook, and the Renderer is another binary.
pub(crate) fn arm(
    restarted: Option<Restarted>,
    exe: PathBuf,
    command: impl Fn(&Path) -> std::io::Result<Command> + Send + Sync + 'static,
) {
    let started = Instant::now();
    let since = restarted.map_or_else(ticks_since_boot, |restarted| restarted.since);
    PANICS.store(restarted.map_or(0, |restarted| restarted.panics), Ordering::Relaxed);
    // An exec keeps the calling thread's mask, and a library's thread may block anything. The terminating
    // signals stay pending until the new image can catch them.
    let mut mask = SigSet::thread_get_mask().unwrap_or(SigSet::empty());
    mask.extend(termination::TERMINATING);
    let restart = move || {
        match STATE.compare_exchange(ARMED, RESTARTING, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {}
            // Returning would abort the process under the thread that is restarting it.
            Err(RESTARTING) => loop {
                std::thread::park();
            },
            Err(_) => return,
        }
        let log = LOG.get().map(|(tees, log)| {
            tees.finish();
            log.as_path()
        });
        let _ = mask.thread_set_mask();
        // A stop that came meanwhile: the new image only cleans up.
        // ponytail: one between this check and the exec is lost; a signalfd kept across the exec would close it.
        if termination::asked() || STATE.load(Ordering::Acquire) == OFF {
            let _ = raise(Signal::SIGTERM);
        }
        let panics = next_count(PANICS.load(Ordering::Relaxed), started.elapsed());
        let marker = Restarted { panics, since }.marker(std::process::id());
        // The path first, for an upgrade since the start; the binary this process runs if that is gone.
        for exe in [&*exe, Path::new(SELF_EXE)] {
            match command(exe) {
                Ok(mut command) => launch::exec(command.env(PANICS_ENV, &marker), log),
                Err(err) => error!("could not prepare to start again: {err}"),
            }
        }
        std::process::abort();
    };
    let _ = RESTART.set((restarted.is_some(), Box::new(restart)));
    hook_panics();
    STATE.store(ARMED, Ordering::Release);
}

/// Puts the restart behind the panic hook now installed: again after `shared::log::init`, which replaces it.
pub(crate) fn hook_panics() {
    let log = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        log(panic);
        if let Some((_, restart)) = RESTART.get() {
            restart();
        }
    }));
}

/// A start that fails in a Supervisor a panic restarted: what broke the last one may be why, so it waits
/// and starts over, and only a stop, asked for meanwhile or already done, gets `err` back. Any other start fails as it always did.
pub(crate) fn retry<E: std::fmt::Display>(err: E) -> E {
    if STATE.load(Ordering::Acquire) == ARMED
        && let Some((true, restart)) = RESTART.get()
    {
        error!("{err}; starting again in {RESTART_COOLDOWN:?}");
        if !within(RESTART_COOLDOWN, termination::asked) {
            PANICS.store(0, Ordering::Relaxed);
            restart();
        }
    }
    err
}

/// A shell that ran for [`RESTART_WINDOW`] starts the count over.
fn next_count(panics: u32, ran: Duration) -> u32 {
    if ran < RESTART_WINDOW { panics + 1 } else { 1 }
}

/// A stop that was asked for stays a stop: a panic in its teardown aborts, and a restart that has not
/// reached its exec cleans up and ends.
pub(crate) fn disarm() {
    STATE.store(OFF, Ordering::Release);
}

/// In a Supervisor a panic re-executed: ends what the old one left and, like the Renderer's brake, waits
/// after [`RESTART_LIMIT`] panics in a row. Returns when the old one's programs are gone, or `None` for a
/// stop asked for meanwhile.
///
/// Only the Renderer is waited for here: the compositor refuses the lock while the old one holds it.
pub(crate) fn recover(restarted: Restarted, root: &Path) -> Option<oneshot::Receiver<()>> {
    let Restarted { panics, since } = restarted;
    let old = instance::prune(root, std::process::id());
    let old = old.map(|old| format!("; it is logged in {}", old.dir.join(instance::LOG).display())).unwrap_or_default();
    notice!("restarted in place after a panic, {panics} in a row{old}");
    let (renderer, programs): (Vec<_>, Vec<_>) = group_leaders_under(Path::new("/proc"), std::process::id(), since)
        .into_iter()
        .partition(|(_, name)| name == RENDERER_BINARY);
    let pids = |groups: Vec<(Pid, String)>| groups.into_iter().map(|(pid, _)| pid).collect();
    end_groups(pids(renderer), Duration::ZERO);
    let (ended_tx, ended) = oneshot::channel();
    let programs = pids(programs);
    let ending = std::thread::spawn(move || {
        end_groups(programs, INHERITED_GRACE);
        let _ = ended_tx.send(());
    });
    if panics as usize > RESTART_LIMIT {
        error!("{panics} panics in a row, each within {RESTART_WINDOW:?} of the start; waiting {RESTART_COOLDOWN:?}");
        PANICS.store(0, Ordering::Relaxed);
        within(RESTART_COOLDOWN, termination::asked);
    }
    if termination::asked() {
        notice!("asked to stop while starting again");
        let _ = ending.join();
        return None;
    }
    Some(ended)
}

/// `parent`'s children started after `since` that lead their own group, as everything long-lived the
/// Supervisor spawns does, with their names. What a launcher left behind before `exec mantle` is older, and
/// a child in a session of its own, a package install, outlives the shell ([`launch::in_new_session`]).
///
/// The Renderer counts whenever it started: a start time has 10 ms steps, and the first one can share its
/// step with `since`. Everything else waits for a Renderer to have run the config.
///
/// ponytail: a child spared here stays a zombie once it ends; collect by pid if they add up.
pub(crate) fn group_leaders_under(proc_root: &Path, parent: u32, since: u64) -> Vec<(Pid, String)> {
    let Ok(entries) = std::fs::read_dir(proc_root) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u64 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read(entry.path().join("stat")).ok()?;
            let stat = String::from_utf8_lossy(&stat);
            // The name in parentheses can hold spaces and parentheses of its own.
            let (name, fields) = stat.split_once('(')?.1.rsplit_once(')')?;
            let fields: Vec<&str> = fields.split_whitespace().collect();
            // Numbered as in proc_pid_stat(5), where the state after the name is field 3.
            let field = |number: usize| fields.get(number - 3)?.parse::<u64>().ok();
            let (ppid, pgrp, session, started) = (field(4)?, field(5)?, field(6)?, field(22)?);
            let ours = started > since || name == RENDERER_BINARY;
            (ppid == u64::from(parent) && pgrp == pid && session != pid && ours)
                .then(|| (Pid::from_raw(pid as i32), name.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Output;
    use std::sync::Mutex;

    use super::*;

    const CASE: &str = "MANTLE_TEST_PANIC_CASE";

    /// Runs the test `name` of this binary alone in a process of its own, as `case`.
    fn run_case(name: &str, case: &str) -> (u32, Output) {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([&format!("crash::tests::{name}"), "--exact", "--nocapture"])
            .env(CASE, case)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        (child.id(), child.wait_with_output().unwrap())
    }

    /// The child's half: a shell started after two panics, whose third comes from two threads at once, both
    /// with a signal blocked and one holding a lock.
    fn panicking_shell(case: &str) {
        let missing = Path::new("/nonexistent/mantle");
        let (gone, stuck) = (case == "moved" || case == "no exe", case == "no exe");
        arm(Some(Restarted { panics: 2, since: 7 }), missing.into(), move |exe| {
            let exe = if (exe == missing && gone) || stuck { missing } else { Path::new("/bin/sh") };
            let script = format!(r#"echo "pid $$ marker ${PANICS_ENV}"; grep Sig /proc/$$/status"#);
            let mut command = Command::new(exe);
            command.args(["-c", &script]);
            Ok(command)
        });
        // As `main` does.
        shared::log::init("test", 0);
        hook_panics();
        match case {
            "disarmed" => {
                disarm();
                let failed = Instant::now();
                retry("a teardown that failed");
                assert!(failed.elapsed() < Duration::from_secs(5), "waited for a restart that cannot come");
            }
            "asked to stop" => {
                termination::watch_signals(&termination::TERMINATING).unwrap();
                raise(Signal::SIGTERM).unwrap();
            }
            // SAFETY: plain FFI. Its abort is the expected end and no core dump's business.
            "no exe" => drop(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }),
            _ => {}
        }
        static HELD: Mutex<()> = Mutex::new(());
        SigSet::from(Signal::SIGCHLD).thread_block().unwrap();
        let first = std::thread::spawn(|| {
            let _held = HELD.lock();
            panic!("first");
        });
        let second = std::thread::spawn(|| panic!("second"));
        println!("plain panics {}", u8::from(first.join().is_err()) + u8::from(second.join().is_err()));
    }

    #[test]
    fn a_panic_on_any_thread_restarts_an_armed_shell_once_under_its_pid() {
        if let Ok(case) = std::env::var(CASE) {
            return panicking_shell(&case);
        }
        let name = "a_panic_on_any_thread_restarts_an_armed_shell_once_under_its_pid";
        let bits =
            |signals: &[Signal]| format!("{:016x}", signals.iter().fold(0u64, |set, it| set | 1 << (*it as i32 - 1)));
        // The path of the start, or the running binary once that path is gone.
        for case in ["armed", "moved"] {
            let (pid, out) = run_case(name, case);
            let text = String::from_utf8_lossy(&out.stdout);
            assert_eq!(text.matches(&format!("pid {pid} marker 3:{pid}:7")).count(), 1, "{case}: {text}");
            let blocked = format!("SigBlk:\t{}", bits(&termination::TERMINATING));
            assert!(text.contains(&blocked), "{case}: only what the new image unblocks is blocked: {text}");
            assert!(!text.contains("plain panics"), "{case}: the old image ran on: {text}");
        }

        let (_, out) = run_case(name, "asked to stop");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&format!("SigPnd:\t{}", bits(&[Signal::SIGTERM]))), "the stop was lost: {text}");

        let (_, out) = run_case(name, "no exe");
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "a failed exec ends half a shell");

        // An asked-for stop, and every process that never armed.
        let (_, out) = run_case(name, "disarmed");
        assert!(String::from_utf8_lossy(&out.stdout).contains("plain panics 2"));
    }

    #[test]
    fn a_shell_that_held_for_a_minute_starts_the_count_over() {
        assert_eq!(next_count(2, RESTART_WINDOW - Duration::from_secs(1)), 3);
        assert_eq!(next_count(2, RESTART_WINDOW), 1);
    }

    #[test]
    fn only_the_process_that_wrote_a_marker_reads_it_back() {
        let restarted = Restarted { panics: 2, since: 7 };
        let parse = |marker: &str| Restarted::parse(OsStr::new(marker), 42);
        assert_eq!(parse(&restarted.marker(42)), Some(restarted));
        for by_hand in ["", "1", "1:0", "2:41:7", "x:42:7", "2:42"] {
            assert_eq!(parse(by_hand), None, "{by_hand:?}");
        }
    }

    #[test]
    fn only_later_children_leading_their_own_group_are_inherited() {
        let proc = tempfile::tempdir().unwrap();
        let rest = "0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0";
        for (pid, stat) in [
            ("10", format!("10 (mantle-renderer) S 7 10 7 {rest} 500 9")),
            ("11", format!("11 (a) b (c) S 7 11 7 {rest} 501 9")),
            ("12", format!("12 (helper) S 7 7 7 {rest} 501 9")),
            ("13", format!("13 (grandchild) S 10 13 7 {rest} 501 9")),
            ("14", format!("14 (install) S 7 14 14 {rest} 501 9")),
            ("15", format!("15 (launcher's) S 7 15 7 {rest} 500 9")),
        ] {
            std::fs::create_dir(proc.path().join(pid)).unwrap();
            std::fs::write(proc.path().join(pid).join("stat"), stat).unwrap();
        }
        std::fs::create_dir(proc.path().join("self")).unwrap();
        let mut found: Vec<_> =
            group_leaders_under(proc.path(), 7, 500).into_iter().map(|(pid, name)| (pid.as_raw(), name)).collect();
        found.sort_unstable();
        assert_eq!(found, [(10, "mantle-renderer".to_string()), (11, "a) b (c".to_string())]);
    }

    /// The clock the marker holds is the one `/proc` counts a child's start in.
    #[test]
    fn a_child_started_after_this_moment_is_later_than_it() {
        use std::os::unix::process::CommandExt;
        let since = ticks_since_boot();
        std::thread::sleep(Duration::from_millis(30));
        let mut child = Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
        let listed = |since| {
            let found = group_leaders_under(Path::new("/proc"), std::process::id(), since);
            found.iter().any(|(pid, _)| pid.as_raw() == child.id() as i32)
        };
        let (later, earlier) = (listed(since), listed(ticks_since_boot() + 1));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(later && !earlier);
    }
}
