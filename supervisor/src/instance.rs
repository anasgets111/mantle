//! One `$XDG_RUNTIME_DIR/mantle/<pid>-<start ms>/` per Supervisor, and how clients pick one (ADR-0222).

use std::ffi::OsString;
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nix::fcntl::{FcntlArg, fcntl};

pub const LOCK: &str = "instance.lock";
pub const LOG: &str = "shell.log";

/// A Supervisor's directory as `list` read it.
#[derive(Clone)]
pub struct Instance {
    pub pid: u32,
    pub dir: PathBuf,
    pub config: PathBuf,
    pub started: SystemTime,
    pub live: bool,
    pub has_log: bool,
}

/// A whole-file `F_OFD_*` request: the Supervisor's claim on its directory.
///
/// Not `flock`, for one property it lacks: an OFD lock can be asked about without being taken. A
/// reader probing with `flock` holds what it tests, and a shell starting in that window finds its
/// own directory taken. Both die with the last descriptor, so a crash frees them like an exit.
fn whole_file(kind: libc::c_int) -> libc::flock {
    libc::flock {
        l_type: kind as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    }
}

/// Takes the lock without blocking. `file` must be open for writing.
pub(crate) fn take_lock(file: &File) -> io::Result<()> {
    fcntl(file, FcntlArg::F_OFD_SETLK(&whole_file(libc::F_WRLCK)))?;
    Ok(())
}

/// Whether anyone holds the lock on `file`. A query: it takes nothing.
pub fn is_locked(file: &File) -> io::Result<bool> {
    let mut lock = whole_file(libc::F_WRLCK);
    fcntl(file, FcntlArg::F_OFD_GETLK(&mut lock))?;
    Ok(lock.l_type != libc::F_UNLCK as libc::c_short)
}

/// Whether a Supervisor still holds `dir`. Only listing reads it, so an unreadable lock may pass for
/// a dead run.
pub fn is_live(dir: &Path) -> bool {
    File::open(dir.join(LOCK)).and_then(|file| is_locked(&file)).unwrap_or(false)
}

/// Creates `root/<pid>-<start ms>/` for this Supervisor and holds its lock for as long as the file
/// lives. The start time makes a reused pid a new directory, so nothing is cleared here.
///
/// ponytail: stopped runs of other pids stay until logout clears the tmpfs; prune by age if that ever pressures it.
pub fn claim(root: &Path, pid: u32, config: &Path) -> io::Result<(PathBuf, File)> {
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    let start = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis();
    let dir = root.join(format!("{pid}-{start}"));
    DirBuilder::new().mode(0o700).create(&dir)?;
    // Before the lock, so a live instance always has a readable `config`.
    std::fs::write(dir.join("config"), config.as_os_str().as_bytes())?;
    let lock = File::create(dir.join(LOCK))?;
    take_lock(&lock)?;
    Ok((dir, lock))
}

/// Every `<pid>-<start ms>` directory under `root` that has a `config`.
pub fn list(root: &Path) -> Vec<Instance> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let (pid, start) = name.to_str()?.split_once('-')?;
            let dir = entry.path();
            let live = is_live(&dir);
            Some(Instance {
                pid: pid.parse().ok()?,
                // A name claiming a future start would outrank every real run, so it is not one, unless
                // its lock is held: the clock stepped back after that shell started.
                started: SystemTime::UNIX_EPOCH
                    .checked_add(Duration::from_millis(start.parse().ok()?))
                    .filter(|started| live || *started <= SystemTime::now())?,
                config: PathBuf::from(OsString::from_vec(std::fs::read(dir.join("config")).ok()?)),
                live,
                has_log: dir.join(LOG).exists(),
                dir,
            })
        })
        .collect()
}

/// Outlasts the Supervisor's slowest shutdown step, a `session_process`'s 5 s stop grace.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// `SIGTERM`, the shutdown Ctrl-C also takes, then waits for the lock: it is released only when the
/// Supervisor exits, so a caller may start the next shell as soon as this returns.
pub fn stop(instance: &Instance) -> Result<(), Box<dyn std::error::Error>> {
    let pid = nix::unistd::Pid::from_raw(instance.pid as i32);
    if let Err(err) = crate::process::gone_is_ok(nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM)) {
        return Err(format!("cannot signal pid {}: {err}", instance.pid).into());
    }
    let deadline = std::time::Instant::now() + STOP_WAIT;
    while is_live(&instance.dir) {
        if std::time::Instant::now() > deadline {
            return Err(format!("pid {} is still running after {STOP_WAIT:?}", instance.pid).into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Deletes what the dead runs of `pid` left under `root`, as a Supervisor that keeps panicking would fill the
/// tmpfs. Keeps the first, whose log says what went wrong, and the newest, which it returns.
pub(crate) fn prune(root: &Path, pid: u32) -> Option<Instance> {
    let mut dead: Vec<_> = list(root).into_iter().filter(|run| run.pid == pid && !run.live).collect();
    dead.sort_by_key(|run| run.started);
    let newest = dead.pop();
    for run in dead.into_iter().skip(1) {
        if let Err(err) = std::fs::remove_dir_all(&run.dir) {
            shared::warn!("could not remove {}: {err}", run.dir.display());
        }
    }
    newest
}

/// Pids wrap, so start time orders instances.
fn newest<'a>(instances: impl Iterator<Item = &'a Instance>) -> Option<&'a Instance> {
    instances.max_by_key(|instance| instance.started)
}

/// The Supervisor `set`, `toggle` and `call` reach. `explicit` is `-c`, never an inherited
/// `$MANTLE_CONFIG_DIR`.
pub fn select_command<'a>(
    instances: &'a [Instance],
    pid: Option<u32>,
    config: &Path,
    explicit: bool,
) -> Result<&'a Instance, String> {
    let live = || instances.iter().filter(|instance| instance.live);
    if let Some(pid) = pid {
        return newest(live().filter(|instance| instance.pid == pid))
            .ok_or_else(|| format!("no running shell with pid {pid}; mantle list shows them"));
    }
    newest(live().filter(|instance| instance.config == config))
        .or_else(|| if explicit { None } else { newest(live()) })
        .ok_or_else(|| match explicit {
            true => format!("no shell is running on {}", config.display()),
            false => "no shell is running".to_string(),
        })
}

/// The shell `mantle log` reads, and a note when it picked one of several live shells; `config` is
/// `-c`.
pub fn select_log<'a>(
    instances: &'a [Instance],
    pid: Option<u32>,
    config: Option<&Path>,
) -> Result<(&'a Instance, Option<String>), String> {
    if let Some(pid) = pid {
        return newest(instances.iter().filter(|instance| instance.pid == pid))
            .map(|instance| (instance, None))
            .ok_or_else(|| format!("no shell with pid {pid}; mantle list shows the running ones"));
    }
    let logs = || instances.iter().filter(|i| i.has_log && config.is_none_or(|config| i.config == config));
    let live = || logs().filter(|instance| instance.live);
    if let Some(instance) = newest(live()) {
        let count = live().count();
        let on = config.map(|config| format!(" on {}", config.display())).unwrap_or_default();
        let pid = instance.pid;
        let note = (count > 1)
            .then(|| format!("{count} shells have a log{on}; showing pid {pid} (newest). --pid picks another"));
        return Ok((instance, note));
    }
    newest(logs()).map(|instance| (instance, None)).ok_or_else(|| match config {
        Some(config) => format!("no shell log this login on {}", config.display()),
        None => "no shell log this login".to_string(),
    })
}

/// `mantle list`'s UPTIME: two units at most.
pub fn format_uptime(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        ..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        3600..86_400 => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
        _ => format!("{}d{:02}h", secs / 86_400, secs / 3600 % 24),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `sleep` stands in for the Supervisor; the lock this process holds for it is released when
    /// it exits, as the kernel does for a real one.
    #[test]
    fn stop_signals_the_supervisor_and_returns_once_its_lock_is_released() {
        use std::os::unix::process::ExitStatusExt;
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let (dir, held) = claim(root.path(), child.id(), Path::new("/cfg")).unwrap();
        let instance = list(root.path()).pop().unwrap();
        let exited = std::thread::spawn(move || {
            let status = child.wait().unwrap();
            drop(held);
            status
        });

        stop(&instance).unwrap();

        assert!(!is_live(&dir), "stop returned before the lock was released");
        assert_eq!(exited.join().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn pruning_keeps_the_first_and_newest_dead_runs_of_this_pid_and_every_other_directory() {
        let root = tempfile::tempdir().unwrap();
        for name in ["42-1000", "42-9", "42-2000", "43-1000", "42-note"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
            std::fs::write(root.path().join(name).join("config"), "/cfg").unwrap();
        }
        let (live, _held) = claim(root.path(), 42, Path::new("/cfg")).unwrap();

        assert_eq!(prune(root.path(), 42).unwrap().dir, root.path().join("42-2000"));

        let mut left: Vec<_> = std::fs::read_dir(root.path()).unwrap().map(|entry| entry.unwrap().path()).collect();
        left.sort();
        let mut kept: Vec<_> = ["42-9", "42-2000", "43-1000", "42-note"].map(|name| root.path().join(name)).into();
        kept.push(live);
        kept.sort();
        assert_eq!(left, kept);
    }

    #[test]
    fn claim_creates_a_private_dir_holding_config_and_a_held_lock() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let root = root.path().join("mantle");

        let (dir, _held) = claim(&root, 42, Path::new("/cfg")).unwrap();

        for private in [&root, &dir] {
            assert_eq!(std::fs::metadata(private).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(std::fs::read(dir.join("config")).unwrap(), b"/cfg");
        assert!(is_live(&dir), "the lock is seen from a second descriptor");
    }

    #[test]
    fn a_live_run_from_before_the_clock_stepped_back_is_listed_and_a_dead_future_name_is_not() {
        let root = tempfile::tempdir().unwrap();
        let ahead = SystemTime::now() + Duration::from_secs(3600);
        let ahead = ahead.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis();
        let locks = [42, 43].map(|pid| {
            let dir = root.path().join(format!("{pid}-{ahead}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("config"), "/cfg").unwrap();
            File::create(dir.join(LOCK)).unwrap()
        });
        take_lock(&locks[0]).unwrap();

        assert_eq!(list(root.path()).iter().map(|run| (run.pid, run.live)).collect::<Vec<_>>(), [(42, true)]);
    }

    fn at(pid: u32, config: &str, age: u64, live: bool, has_log: bool) -> Instance {
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1000 - age);
        Instance { pid, dir: PathBuf::new(), config: config.into(), started, live, has_log }
    }

    fn pid(selected: Result<&Instance, String>) -> Result<u32, String> {
        selected.map(|instance| instance.pid)
    }

    fn log_pid(selected: Result<(&Instance, Option<String>), String>) -> Result<(u32, Option<String>), String> {
        selected.map(|(instance, note)| (instance.pid, note))
    }

    #[test]
    fn commands_reach_the_newest_live_on_this_config_and_fall_back_only_without_dash_c() {
        let a = Path::new("/a");
        let running = [at(900, "/a", 50, true, true), at(100, "/a", 5, true, true), at(7, "/b", 1, true, true)];
        assert_eq!(pid(select_command(&running, None, a, false)), Ok(100), "newest, not highest pid");
        assert_eq!(pid(select_command(&running, Some(900), a, true)), Ok(900));
        assert_eq!(pid(select_command(&running, None, Path::new("/c"), false)), Ok(7), "any live without -c");
        assert!(select_command(&running, None, Path::new("/c"), true).is_err(), "-c names the one it wants");

        let dead = [at(5, "/a", 5, false, true)];
        assert!(select_command(&dead, Some(5), a, false).is_err(), "a dead pid takes no command");
        assert!(select_command(&dead, None, a, false).is_err());
    }

    #[test]
    fn log_reads_the_newest_live_with_a_log_then_the_newest_dead_run() {
        let a = Path::new("/a");
        let instances = [
            at(1, "/a", 50, false, true),
            at(2, "/a", 40, true, true),
            at(3, "/b", 30, true, true),
            at(4, "/b", 1, true, false),
        ];
        assert_eq!(
            log_pid(select_log(&instances, None, Some(a))),
            Ok((2, None)),
            "-c narrows; a dead run is not counted"
        );
        assert_eq!(log_pid(select_log(&instances[..1], None, None)), Ok((1, None)), "nothing live: the last run");
        assert_eq!(log_pid(select_log(&instances, Some(1), None)), Ok((1, None)), "a kept dead run is readable by pid");
        assert_eq!(
            log_pid(select_log(&instances, None, None)),
            Ok((3, Some("2 shells have a log; showing pid 3 (newest). --pid picks another".into()))),
            "a terminal-started shell has nothing to read, and is not counted"
        );
        assert!(select_log(&instances, Some(9), None).is_err());
        assert!(select_log(&instances, None, Some(Path::new("/c"))).is_err());
    }
}
