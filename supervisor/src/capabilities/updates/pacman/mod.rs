//! Arch's `pacman`, as an `mantle.updates` backend (ADR-0034, ADR-0134). Everything under here
//! knows about `/etc/pacman.conf`, `pacman`'s own stdout and the AUR; nothing above the trait does.

pub mod aur;
pub mod check;
pub mod install;

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use shared::warn;

use super::backend::{Backend, CheckReport, InstallCommand, InstallStep};

/// The programs a check runs, looked up in `PATH`; tests point them at fakes.
pub struct Programs<'a> {
    pacman: &'a str,
    pacman_conf: &'a str,
    checkupdates: &'a str,
    curl: &'a str,
    vercmp: &'a str,
}

const PROGRAMS: Programs = Programs {
    pacman: "pacman",
    pacman_conf: "pacman-conf",
    checkupdates: "checkupdates",
    curl: "curl",
    vercmp: "vercmp",
};

/// Checks sync into their own db root; installs use the real one.
pub struct PacmanBackend {
    aur_helper: Option<&'static str>,
    aur: AtomicBool,
    install: Mutex<install::Progress>,
}

impl PacmanBackend {
    pub fn new(aur_helper: Option<&'static str>) -> Self {
        Self { aur_helper, aur: AtomicBool::new(false), install: Mutex::default() }
    }

    /// The helper to check and install through: detected and asked for.
    fn active_helper(&self) -> Option<&'static str> {
        self.aur_helper.filter(|_| self.aur.load(Ordering::Relaxed))
    }

    fn missing_helper(&self) -> Option<String> {
        (self.aur.load(Ordering::Relaxed) && self.aur_helper.is_none()).then(|| aur::NO_HELPER.to_string())
    }
}

impl Backend for PacmanBackend {
    fn name(&self) -> &'static str {
        "pacman"
    }

    fn check(&self) -> Result<CheckReport, String> {
        // Per login like `checkupdates`' `/tmp/checkup-db-$UID`, but in the 0700 runtime dir.
        let sync_root =
            shared::runtime_root().map_err(|err| format!("no directory to sync into: {err}"))?.join("pacman");
        let mut report = check_against_the_sync_root(&PROGRAMS, &sync_root, self.active_helper().is_some())?;
        report.aur_error = report.aur_error.or_else(|| self.missing_helper());
        Ok(report)
    }

    /// Root upgrade against real `/etc/pacman.conf` and `/var/lib/pacman`. `pkexec` triggers
    /// Mantle's registered polkit agent instead of requiring a terminal. An active AUR helper runs
    /// as the user instead and elevates itself (ADR-0250).
    /// `LC_ALL=C` keeps the progress lines untranslated, and `pkexec` passes it on. It is set outside
    /// `pkexec` so the program polkit sees stays `pacman`, which the packaged rule matches.
    fn install_command(&self) -> InstallCommand {
        *self.install.lock().expect("mutex poisoned") = install::Progress::default();
        let tail = match self.active_helper() {
            Some(helper) => [vec![helper.to_string()], aur::install_arguments(helper)].concat(),
            None => ["pkexec", "pacman", "-Syu", "--noconfirm"].map(String::from).to_vec(),
        };
        InstallCommand { program: "env".to_string(), arguments: [vec!["LC_ALL=C".to_string()], tail].concat() }
    }

    fn parse_install_step(&self, line: &str) -> Option<InstallStep> {
        install::parse_install_step(&mut self.install.lock().expect("mutex poisoned"), line)
    }

    fn aur_helper(&self) -> Option<&'static str> {
        self.aur_helper
    }

    fn set_aur(&self, enabled: bool) -> Option<String> {
        self.aur.store(enabled, Ordering::Relaxed);
        let missing = self.missing_helper();
        if let Some(error) = &missing {
            warn!("aur requested: {error}");
        }
        missing
    }
}

/// Syncs and checks in `sync_root`, never in the real db (ADR-0034, amended ADR-0113): a `-Sy`
/// there without the `-u` would leave a partial upgrade. `checkupdates` links the real `local/` in
/// and writes only the sync dbs, which persist between checks so an unchanged mirror db is not
/// downloaded again.
fn check_against_the_sync_root(programs: &Programs, sync_root: &Path, aur: bool) -> Result<CheckReport, String> {
    std::fs::create_dir_all(sync_root).map_err(|err| format!("failed to create {}: {err}", sync_root.display()))?;
    // Every shell in the login shares `sync_root`; each `checkupdates` holds this too.
    // ponytail: a busy lock fails the check, retried on the failed-check backoff. Upgrade: block with
    // `F_OFD_SETLKW` (the check already runs on a blocking thread).
    let path = sync_root.join("check.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path);
    let lock = lock.map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    crate::instance::take_lock(&lock).map_err(|err| match err.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => "another shell is checking for updates".to_string(),
        _ => format!("failed to lock {}: {err}", path.display()),
    })?;
    // Holding the lock means no `pacman -Sy` runs here, so a `db.lck` is one a timed-out check's
    // killed pacman left, which would fail every later sync.
    let _ = std::fs::remove_file(sync_root.join("db.lck"));

    let mut packages = check::outdated(programs, sync_root, &lock)?;
    let aur_error = if aur {
        check::foreign(programs, sync_root)
            .and_then(|foreign| aur::check(programs, &foreign))
            .map(|found| packages.extend(found))
            .err()
    } else {
        None
    };
    Ok(CheckReport { packages, aur_error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::fake_program;

    #[test]
    fn a_check_runs_each_program_with_its_arguments_and_reads_their_answers() {
        let dir = tempfile::tempdir().unwrap();
        let fake =
            |name: &str, answers: &str| fake_program(dir.path(), name, &format!("case \"$*\" in {answers} esac"));
        let pacman_conf = fake("pacman-conf", "*IgnorePkg) echo 'zoom*' ;;");
        // Fails on a pacman lock, as `checkupdates` does when its `-Sy` cannot lock the db.
        let checkupdates = fake(
            "checkupdates",
            r#"*) [ -e "$CHECKUPDATES_DB/db.lck" ] && { echo '==> ERROR: Cannot fetch updates' >&2; exit 1; }
               echo "db $CHECKUPDATES_DB" >> "$(dirname "$0")/argv"; echo 'linux 6.9.1-1 -> 6.9.2-1' ;;"#,
        );
        let curl = fake("curl", r#"*aur.archlinux.org*) printf '{"results":[{"Name":"paru","Version":"2.1-1"}]}' ;;"#);
        let pacman = fake(
            "pacman",
            r#"*-Sddp*) echo 'linux 1024' ;; *-Qm) printf 'paru 2.0-1\nzoom 1-1\n' ;;
               *-Si*) printf 'Repository      : core\nName            : linux\nInstalled Size  : 2.00 KiB\n' ;;"#,
        );
        let vercmp = fake("vercmp", "*) echo 1 ;;");
        let programs = Programs {
            pacman: &pacman,
            pacman_conf: &pacman_conf,
            checkupdates: &checkupdates,
            curl: &curl,
            vercmp: &vercmp,
        };
        let sync_root = tempfile::tempdir().unwrap();
        // Left by a check whose pacman the timeout killed.
        std::fs::write(sync_root.path().join("db.lck"), "").unwrap();

        let report = check_against_the_sync_root(&programs, sync_root.path(), true).unwrap();

        let found: Vec<_> = report
            .packages
            .iter()
            .map(|p| {
                (p.name.as_str(), p.new_version.as_str(), p.repository.as_str(), p.download_size, p.installed_size)
            })
            .collect();
        assert_eq!(found, [("linux", "6.9.2-1", "core", 1024, 2048), ("paru", "2.1-1", "aur", 0, 0)]);
        assert_eq!(report.aur_error, None);
        let root = sync_root.path().display();
        let pacman_args = format!("--dbpath {root} --color never");
        let expected = [
            "checkupdates --nocolor".to_string(),
            format!("db {root}"),
            format!("pacman {pacman_args} -Sddp --print-format %n %s linux"),
            format!("pacman {pacman_args} -Si linux"),
            "pacman-conf IgnorePkg".to_string(),
            format!("pacman {pacman_args} -Qm"),
            "curl --silent --show-error --fail --max-time 30 https://aur.archlinux.org/rpc/v5/info \
             --data-urlencode arg[]=paru"
                .to_string(),
            "vercmp 2.1-1 2.0-1".to_string(),
        ];
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        assert_eq!(argv.lines().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_second_shell_skips_its_check_while_another_shells_sync_runs_even_orphaned() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let fake = |name: &str, body: &str| fake_program(dir.path(), name, body);
        // A's sync leaves a process behind until the test opens the gate, as a `pacman -Sy`
        // outliving its Supervisor would, holding its stdin (`sh` gives a background job
        // `/dev/null` unless redirected); B's finishes at once.
        let wait =
            format!("i=0; while [ ! -e '{}' ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done", gate.display());
        let checkupdates_a = fake("checkupdates-a", &format!("exec 3<&0; ( {wait} ) <&3 >/dev/null 2>&1 &\nexit 2"));
        let checkupdates_b = fake("checkupdates-b", "exit 2");
        let sync_root = tempfile::tempdir().unwrap();
        let check = |checkupdates: &str| {
            let programs = Programs { pacman: "", pacman_conf: "", checkupdates, curl: "", vercmp: "" };
            check_against_the_sync_root(&programs, sync_root.path(), false)
        };

        assert!(check(&checkupdates_a).is_ok());
        let b = check(&checkupdates_b);
        std::fs::write(&gate, "").unwrap();
        assert_eq!(b.unwrap_err(), "another shell is checking for updates");

        let after = (0..1000).find_map(|_| {
            let found = check(&checkupdates_b).ok();
            found.is_none().then(|| std::thread::sleep(std::time::Duration::from_millis(10)));
            found
        });
        assert!(after.is_some(), "a check once the sync ends takes the lock");

        let failing = fake("checkupdates-c", "echo '==> ERROR: Cannot fetch updates' >&2; exit 1");
        let error = check(&failing).unwrap_err();
        assert!(error.ends_with("checkupdates-c failed: ==> ERROR: Cannot fetch updates"), "{error}");
    }

    #[test]
    fn the_backend_names_itself_after_the_command_a_config_would_recognize() {
        let backend = PacmanBackend::new(None);
        assert_eq!(backend.name(), "pacman");

        let command = backend.install_command();
        assert_eq!(command.program, "env");
        assert_eq!(command.arguments, ["LC_ALL=C", "pkexec", "pacman", "-Syu", "--noconfirm"]);
    }

    #[test]
    fn a_detected_helper_installs_only_once_aur_is_asked_for() {
        let backend = PacmanBackend::new(Some("paru"));
        assert_eq!(backend.install_command().arguments[1], "pkexec");

        assert_eq!(backend.set_aur(true), None);
        let command = backend.install_command();
        assert_eq!(command.arguments, ["LC_ALL=C", "paru", "-Syu", "--noconfirm", "--sudo", "pkexec", "--nosudoloop"]);
    }
}
