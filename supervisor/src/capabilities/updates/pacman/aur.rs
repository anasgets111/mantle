//! AUR half of the pacman backend (ADR-0250): helper detection, the helper's `-Qua` check, and its
//! install argv.

use std::ffi::OsStr;
use std::path::Path;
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

/// `--noconfirm` also skips PKGBUILD review, and `--sudo pkexec` sends the elevation prompt to
/// Mantle's polkit agent, since no terminal can take a `sudo` password. The sudo loop is forced off:
/// pkexec has no `-v`, and yay retries a failed `-v` forever. yay colours its output even without a
/// tty, so `--color never` keeps escape codes out of `install_log`.
pub fn install_arguments(helper: &str) -> Vec<String> {
    let no_sudo_loop = if helper == "yay" { "--sudoloop=false" } else { "--nosudoloop" };
    ["-Syu", "--noconfirm", "--color", "never", "--sudo", "pkexec", no_sudo_loop].map(String::from).to_vec()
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
