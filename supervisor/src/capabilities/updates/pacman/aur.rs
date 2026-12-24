//! AUR half of the pacman backend (ADR-0250): helper detection, the helper's `-Qua` check, and its
//! install argv.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use shared::state::updates::UpdateCandidate;

use super::super::backend::{program_is_in, run};
use super::check::parse_upgrades;

/// Detection order when several are installed.
const HELPERS: [&str; 2] = ["paru", "yay"];

pub const NO_HELPER: &str = "no AUR helper found (paru, yay)";

pub fn detect_helper() -> Option<&'static str> {
    std::env::var_os("PATH").and_then(|path| first_helper(&path))
}

fn first_helper(path: &OsStr) -> Option<&'static str> {
    HELPERS.into_iter().find(|helper| program_is_in(path, helper))
}

/// Where polkit reads the packaged rules from and we can look: `/etc/polkit-1/rules.d` is closed to users.
const RULES: [&str; 2] =
    ["/usr/share/polkit-1/rules.d/50-mantle.rules", "/usr/local/share/polkit-1/rules.d/50-mantle.rules"];

/// Whether [`RULES`] will let every later root step of `helper`'s update through: they cover `wheel`
/// only, under systemd.
pub fn rule_applies(helper: &str) -> bool {
    let wheel = nix::unistd::Group::from_name("wheel").ok().flatten();
    RULES.iter().any(|rule| Path::new(rule).exists())
        && Path::new("/run/systemd/system").exists()
        && wheel.is_some_and(|wheel| nix::unistd::getgroups().is_ok_and(|groups| groups.contains(&wheel.gid)))
        && !(helper == "paru" && paru_config().is_some_and(drops_sudo_flags))
}

/// The config file paru reads, in its own order.
fn paru_config() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PARU_CONF") {
        return Some(path.into());
    }
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|path| path.is_absolute());
    let config = config.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(config.join("paru/paru.conf")).filter(|path| path.exists()).or_else(|| Some("/etc/paru.conf".into()))
}

/// Whether paru's config sets `Chroot` or `LocalRepo`, whose root steps leave out `--sudoflags`, so
/// they would run outside the unit the rule names.
fn drops_sudo_flags(config: PathBuf) -> bool {
    let mut files = vec![config];
    let mut next = 0;
    while let Some(file) = files.get(next) {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for line in text.lines() {
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            match key.trim() {
                "Chroot" | "LocalRepo" => return true,
                "Include" if !files.contains(&value.trim().into()) => files.push(value.trim().into()),
                _ => {}
            }
        }
        next += 1;
    }
    false
}

/// The helper's `-Syu`. `--noconfirm` also skips PKGBUILD review. No terminal can take a `sudo`
/// password, so the helper elevates through polkit, and its sudo loop is forced off: neither program
/// below has a `-v`, and yay retries a failed `-v` forever. yay colours its output even without a tty,
/// so `--color never` keeps escape codes out of `install_log`.
///
/// With the `one_approval` rule, one `pkexec` starts the helper, still as the user, in a system unit,
/// and the rule passes root steps asked for from inside it, however late (ADR-0436). Without the rule
/// every step is a `pkexec`, whose kept approval runs out after 5 minutes.
///
/// The unit's shell copies this process's environment from `/proc`, since `--setenv` would show a proxy
/// password in the process list. It also adds the options, so the command ends in `yay -Syu`: `pkexec`
/// shows only a command's two ends in its prompt. `--pacman` is absolute so a `pacman` earlier in `PATH`
/// never runs as root.
pub fn install_arguments(helper: &str, one_approval: bool) -> Vec<String> {
    let no_sudo_loop = if helper == "yay" { "--sudoloop=false" } else { "--nosudoloop" };
    let options = format!("--noconfirm --color never {no_sudo_loop}");
    if !one_approval {
        let command = format!("LC_ALL=C {helper} -Syu {options} --sudo pkexec");
        return command.split(' ').map(String::from).collect();
    }
    let run = "--quiet --collect --wait --pipe --expand-environment=no";
    let step = format!("--unit=mantle-update-step --no-ask-password {run} --setenv=LC_ALL=C --setenv=HOME=/root");
    let root = format!("--pacman /usr/bin/pacman --sudo /usr/bin/systemd-run --sudoflags '{step}'");
    let script = format!(
        r#"while IFS= read -rd '' v; do export "$v"; done <"/proc/$0/environ" 2>/dev/null
export LC_ALL=C; exec "$@" {options} {root}"#
    );
    let (uid, pid) = (nix::unistd::getuid(), std::process::id());
    let unit = format!(
        "LC_ALL=C pkexec /usr/bin/systemd-run --unit=mantle-update --uid={uid} {run} \
         -pNoNewPrivileges=yes -pOOMPolicy=continue -- /usr/bin/bash -c"
    );
    let command = [script, pid.to_string(), helper.to_string(), "-Syu".to_string()];
    unit.split(' ').map(String::from).chain(command).collect()
}

/// AUR upgrades, as `helper -Qua` lists them against the synced `db_path`: the helper applies its
/// own config (IgnorePkg, devel packages) the way its `-Syu` will.
pub fn check(helper: &str, db_path: &Path) -> Result<Vec<UpdateCandidate>, String> {
    // Both helpers exit 1 with no updates; an error also says why on stderr.
    let failed = |code: Option<i32>, stderr: &str| code.is_none_or(|code| code != 0 && !stderr.trim().is_empty());
    let listed = run(Command::new(helper).args(["-Qua", "--color", "never", "--dbpath"]).arg(db_path), failed)?;
    Ok(parse_upgrades(&listed)
        .into_iter()
        .map(|(name, old_version, new_version)| UpdateCandidate {
            name,
            old_version,
            new_version,
            download_size: 0,
            installed_size: 0,
            repository: "aur".to_string(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paru_config_whose_root_steps_drop_the_sudo_flags_is_spotted_through_its_includes() {
        let dir = tempfile::tempdir().unwrap();
        let (own, shared) = (dir.path().join("own.conf"), dir.path().join("shared.conf"));
        std::fs::write(&own, format!("[options]\n#Chroot\nInclude = {}\n", shared.display())).unwrap();
        std::fs::write(&shared, format!("#LocalRepo\nInclude = {}\n", own.display())).unwrap();
        assert!(!drops_sudo_flags(own.clone()), "commented out, and an include loop ends");
        std::fs::write(&shared, "LocalRepo = /srv/aur\n").unwrap();
        assert!(drops_sudo_flags(own));
        std::fs::write(&shared, "Chroot\n").unwrap();
        assert!(drops_sudo_flags(shared));
    }
    use crate::capabilities::test_support::fake_program;

    #[test]
    fn a_helper_lists_upgrades_and_only_stderr_turns_its_exit_1_into_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = Path::new("/sync");
        // yay's age tag and paru's `[ignored]` both trail the line.
        let listing = fake_program(
            dir.path(),
            "listing",
            "printf 'tool 1.0-1 -> 1.1-1 [61d18h]\\nplain 2-1 -> 3-1\\nheld 1-1 -> 2-1 [ignored]\\n'",
        );
        let found: Vec<_> =
            check(&listing, db).unwrap().into_iter().map(|c| (c.name, c.new_version, c.repository)).collect();
        assert_eq!(
            found,
            [("tool", "1.1-1", "aur"), ("plain", "3-1", "aur")].map(|(n, v, r)| (
                n.to_string(),
                v.to_string(),
                r.to_string()
            ))
        );
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        assert_eq!(argv, "listing -Qua --color never --dbpath /sync\n");

        let none = fake_program(dir.path(), "none", "exit 1");
        assert_eq!(check(&none, db).unwrap(), []);
        let offline = fake_program(dir.path(), "offline", "echo 'error: failed to fetch' >&2; exit 1");
        assert!(check(&offline, db).unwrap_err().ends_with("offline failed: error: failed to fetch"));
    }
}
