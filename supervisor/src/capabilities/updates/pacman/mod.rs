//! Arch's `pacman`, as an `mantle.updates` backend (ADR-0034, ADR-0134). Everything under here
//! knows about `/etc/pacman.conf`, `pacman`'s own stdout and the AUR; nothing above the trait does.

pub mod aur;
pub mod check;
pub mod install;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use shared::warn;

use super::backend::{Backend, CheckReport, InstallCommand, InstallStep, private_lists};

/// The programs a check runs, looked up in `PATH`; tests point them at fakes.
pub struct Programs<'a> {
    pacman: &'a str,
    checkupdates: &'a str,
}

const PROGRAMS: Programs = Programs { pacman: "pacman", checkupdates: "checkupdates" };

/// Checks sync into their own db root; installs use the real one.
pub struct PacmanBackend {
    aur_helper: Option<&'static str>,
    aur: AtomicBool,
}

impl PacmanBackend {
    pub fn new(aur_helper: Option<&'static str>) -> Self {
        Self { aur_helper, aur: AtomicBool::new(false) }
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
        let sync_root = private_lists("pacman")?;
        let mut report = check_against_the_sync_root(&PROGRAMS, &sync_root, self.active_helper())?;
        report.aur_error = report.aur_error.or_else(|| self.missing_helper());
        Ok(report)
    }

    /// Root upgrade against real `/etc/pacman.conf` and `/var/lib/pacman`. `pkexec` triggers
    /// Mantle's registered polkit agent instead of requiring a terminal. An active AUR helper runs
    /// as the user instead and elevates itself (ADR-0250, ADR-0436).
    /// `LC_ALL=C` keeps the progress lines untranslated, and `pkexec` passes it on. It is set outside
    /// `pkexec` so the program polkit sees stays `pacman`, which the packaged rule matches.
    fn install_command(&self) -> InstallCommand {
        let arguments = match self.active_helper() {
            Some(helper) => aur::install_arguments(helper, aur::rule_applies(helper)),
            None => {
                ["LC_ALL=C", "pkexec", "pacman", "-Syu", "--noconfirm", "--color", "never"].map(String::from).to_vec()
            }
        };
        InstallCommand { program: "env".to_string(), arguments }
    }

    fn parse_install_step(&self, progress: &mut InstallStep, line: &str) -> bool {
        install::parse_install_step(progress, line)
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
fn check_against_the_sync_root(
    programs: &Programs,
    sync_root: &Path,
    aur_helper: Option<&str>,
) -> Result<CheckReport, String> {
    std::fs::create_dir_all(sync_root).map_err(|err| format!("failed to create {}: {err}", sync_root.display()))?;
    // Every shell of the user shares `sync_root`; each `checkupdates` holds this too.
    // ponytail: a busy lock fails the check, retried on the failed-check backoff. Upgrade: block with
    // `F_OFD_SETLKW` (the check already runs on a blocking thread).
    let path = sync_root.join("check.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path);
    let lock = lock.map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    crate::instance::take_lock(&lock).map_err(|err| match err.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => "another shell is checking for updates".to_string(),
        _ => format!("failed to lock {}: {err}", path.display()),
    })?;
    // Holding the lock means no `pacman -Sy` runs here, so a `db.lck` is one a killed pacman left,
    // which would fail every later sync, and a `sync/download-*` is its partial download.
    let _ = std::fs::remove_file(sync_root.join("db.lck"));
    for entry in std::fs::read_dir(sync_root.join("sync")).into_iter().flatten().flatten() {
        if entry.file_name().as_encoded_bytes().starts_with(b"download-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }

    let mut packages = check::outdated(programs, sync_root, &lock)?;
    let aur_error =
        aur_helper.and_then(|helper| aur::check(helper, sync_root).map(|found| packages.extend(found)).err());
    Ok(CheckReport { packages, aur_error })
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::capabilities::test_support::fake_program;

    #[test]
    fn a_check_runs_each_program_with_its_arguments_and_reads_their_answers() {
        let dir = tempfile::tempdir().unwrap();
        let fake =
            |name: &str, answers: &str| fake_program(dir.path(), name, &format!("case \"$*\" in {answers} esac"));
        // Fails on a pacman lock, as `checkupdates` does when its `-Sy` cannot lock the db.
        let checkupdates = fake(
            "checkupdates",
            r#"*) [ -e "$CHECKUPDATES_DB/db.lck" ] && { echo '==> ERROR: Cannot fetch updates' >&2; exit 1; }
               echo "db $CHECKUPDATES_DB" >> "$(dirname "$0")/argv"; echo 'linux 6.9.1-1 -> 6.9.2-1' ;;"#,
        );
        let paru = fake("paru", "*-Qua*) echo 'paru 2.0-1 -> 2.1-1' ;;");
        let pacman = fake(
            "pacman",
            r#"*-Sddp*) echo 'linux 1024' ;;
               *-Si*) printf 'Repository      : core\nName            : linux\nInstalled Size  : 2.00 KiB\n' ;;"#,
        );
        let programs = Programs { pacman: &pacman, checkupdates: &checkupdates };
        let sync_root = tempfile::tempdir().unwrap();
        // Left by a check whose pacman the timeout killed, beside a finished sync's db.
        std::fs::write(sync_root.path().join("db.lck"), "").unwrap();
        let sync = sync_root.path().join("sync");
        std::fs::create_dir_all(sync.join("download-aPNZTA")).unwrap();
        std::fs::write(sync.join("download-aPNZTA/core.db.part"), "x").unwrap();
        std::fs::write(sync.join("core.db"), "x").unwrap();

        let report = check_against_the_sync_root(&programs, sync_root.path(), Some(&paru)).unwrap();

        let found: Vec<_> = report
            .packages
            .iter()
            .map(|p| {
                (p.name.as_str(), p.new_version.as_str(), p.repository.as_str(), p.download_size, p.installed_size)
            })
            .collect();
        assert_eq!(found, [("linux", "6.9.2-1", "core", 1024, 2048), ("paru", "2.1-1", "aur", 0, 0)]);
        assert_eq!(report.aur_error, None);
        assert!(!sync.join("download-aPNZTA").exists() && sync.join("core.db").exists());
        let root = sync_root.path().display();
        let pacman_args = format!("--dbpath {root} --color never");
        let expected = [
            "checkupdates --nocolor".to_string(),
            format!("db {root}"),
            format!("pacman {pacman_args} -Sddp --print-format %n %s linux"),
            format!("pacman {pacman_args} -Si linux"),
            format!("paru -Qua --color never --dbpath {root}"),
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
            let programs = Programs { pacman: "", checkupdates };
            check_against_the_sync_root(&programs, sync_root.path(), None)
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
        assert!(error.ends_with("checkupdates-c failed: Cannot fetch updates"), "{error}");
    }

    #[test]
    fn the_backend_names_itself_after_the_command_a_config_would_recognize() {
        let backend = PacmanBackend::new(None);
        assert_eq!(backend.name(), "pacman");

        let command = backend.install_command();
        assert_eq!(command.program, "env");
        assert_eq!(command.arguments, ["LC_ALL=C", "pkexec", "pacman", "-Syu", "--noconfirm", "--color", "never"]);
    }

    #[test]
    fn a_detected_helper_installs_only_once_aur_is_asked_for() {
        let backend = PacmanBackend::new(Some("paru"));
        assert_eq!(backend.install_command().arguments[1], "pkexec");

        assert_eq!(backend.set_aur(true), None);
        assert!(backend.install_command().arguments.contains(&"paru".to_string()));
    }

    #[test]
    fn without_the_rule_the_helper_asks_through_pkexec_at_every_step() {
        assert_eq!(
            aur::install_arguments("paru", false),
            ["LC_ALL=C", "paru", "-Syu", "--noconfirm", "--color", "never", "--nosudoloop", "--sudo", "pkexec"]
        );
    }

    /// The unit names must be the ones the packaged rule trusts, and the unit must carry the
    /// `NoNewPrivileges` it asks for, or an update fails at its first root step.
    #[test]
    fn with_the_rule_the_update_and_its_steps_run_in_the_units_the_rule_names() {
        let command = aur::install_arguments("yay", true).join(" ");
        let rule = include_str!("../../../../../packaging/polkit-1/rules.d/50-mantle.rules");
        assert!(command.starts_with("LC_ALL=C pkexec /usr/bin/systemd-run --unit=mantle-update --uid="));
        assert!(rule.contains(r#"subject.system_unit == "mantle-update.service" && subject.no_new_privileges"#));
        assert!(command.contains(" -pNoNewPrivileges=yes "));
        assert!(rule.contains(r#"action.lookup("unit") == "mantle-update-step.service""#));
        assert!(command.contains(" --sudoflags '--unit=mantle-update-step --no-ask-password "));
        assert!(command.ends_with(" yay -Syu"), "the end is what the password prompt shows");
    }

    #[test]
    fn the_unit_gets_this_process_environment_without_it_showing_in_the_arguments() {
        let arguments = aur::install_arguments("yay", true);
        let script = &arguments[arguments.iter().position(|argument| argument == "-c").unwrap() + 1];
        let mut child = Command::new("sleep").arg("60").env("PROXY", "a 'b\n$c").env("LC_ALL", "x").spawn().unwrap();
        let printed = Command::new("bash")
            .args(["-c", script, &child.id().to_string()])
            .args(["bash", "-c", r#"printf '%s|' "$PROXY" "$LC_ALL" "${@: -2}""#, "helper"])
            .env_clear()
            .output();
        child.kill().unwrap();
        child.wait().unwrap();
        let printed = String::from_utf8(printed.unwrap().stdout).unwrap();
        assert!(printed.starts_with("a 'b\n$c|C|--sudoflags|--unit=mantle-update-step "), "{printed}");
    }
}
