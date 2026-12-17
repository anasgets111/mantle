//! Repo half of the pacman check (ADR-0428). `checkupdates` syncs the repo dbs into a private db
//! root, as pacman itself, and lists the upgrades; `pacman` then reads sizes and repositories there.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use shared::state::updates::UpdateCandidate;

use super::super::backend::{run, run_for};
use super::Programs;

/// A first sync downloads every repo db, ~11 MiB on Arch: room for a slow link.
const SYNC_TIMEOUT: Duration = Duration::from_secs(600);

/// Syncs `db_path` and lists what an upgrade would bring in from the repos.
pub fn outdated(programs: &Programs, db_path: &Path, lock: &File) -> Result<Vec<UpdateCandidate>, String> {
    let listed = run_for(
        Command::new(programs.checkupdates)
            .arg("--nocolor")
            .env("CHECKUPDATES_DB", db_path)
            // The check's lock as stdin, which nothing reads: a `pacman -Sy` orphaned by its
            // Supervisor's exit holds the lock until it ends.
            .stdin(lock.try_clone().map_err(|err| format!("failed to pass the lock to checkupdates: {err}"))?),
        // 2 means no updates.
        |code, _| !matches!(code, Some(0 | 2)),
        SYNC_TIMEOUT,
    )?;
    let upgrades = parse_upgrades(&listed);
    if upgrades.is_empty() {
        return Ok(Vec::new());
    }
    let query = |args: &[&str]| pacman(programs.pacman, db_path, args);
    let names: Vec<&str> = upgrades.iter().map(|(name, _, _)| name.as_str()).collect();
    // `-Sp` sizes the download as pacman would, `0` once cached; only `-Si` has the installed size.
    let downloads = parse_downloads(&query(&[&["-Sddp", "--print-format", "%n %s"], &names[..]].concat())?);
    let info = parse_info(&query(&[&["-Si"], &names[..]].concat())?);
    Ok(upgrades
        .into_iter()
        .map(|(name, old_version, new_version)| {
            let (repository, installed_size) = info.get(&name).cloned().unwrap_or_default();
            UpdateCandidate {
                download_size: downloads.get(&name).copied().unwrap_or_default(),
                installed_size,
                repository,
                name,
                old_version,
                new_version,
            }
        })
        .collect())
}

/// The installed packages no repo under `db_path` carries, as `(name, installed version)`, less
/// those `IgnorePkg` names: the AUR helpers' `-Syu` skips them, so they would be reported forever.
pub fn foreign(programs: &Programs, db_path: &Path) -> Result<Vec<(String, String)>, String> {
    let ignored = run(Command::new(programs.pacman_conf).arg("IgnorePkg"), failed)?;
    Ok(parse_foreign(&pacman(programs.pacman, db_path, &["-Qm"])?, &ignored))
}

/// `-Qm` lines, less names an `IgnorePkg` line matches.
fn parse_foreign(text: &str, ignored: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| !ignored.lines().any(|pattern| fnmatch(pattern, name)))
        .map(|(name, version)| (name.to_string(), version.to_string()))
        .collect()
}

/// libalpm's `_alpm_fnmatch`, which `IgnorePkg` entries match with, globs included.
fn fnmatch(pattern: &str, name: &str) -> bool {
    let (Ok(pattern), Ok(name)) = (CString::new(pattern), CString::new(name)) else { return false };
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), 0) == 0 }
}

fn pacman(pacman: &str, db_path: &Path, args: &[&str]) -> Result<String, String> {
    run(Command::new(pacman).arg("--dbpath").arg(db_path).args(["--color", "never"]).args(args), failed)
}

/// A query that matches nothing exits 1, so exit 1 fails only on a stderr line that is not a
/// `warning:`, such as a `pacman.conf` that fails to parse.
fn failed(code: Option<i32>, stderr: &str) -> bool {
    match code {
        Some(0) => false,
        Some(1) => stderr.lines().any(|line| !line.trim().is_empty() && !line.starts_with("warning:")),
        _ => true,
    }
}

/// `checkupdates`' `name old -> new` lines; it has already left out `[ignored]` packages.
fn parse_upgrades(text: &str) -> Vec<(String, String, String)> {
    text.lines()
        .filter_map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [name, old, "->", new] => Some((name.to_string(), old.to_string(), new.to_string())),
            _ => None,
        })
        .collect()
}

/// `--print-format '%n %s'` lines: name and download bytes.
fn parse_downloads(text: &str) -> HashMap<String, i64> {
    text.lines()
        .filter_map(|line| line.split_once(' '))
        .filter_map(|(name, size)| Some((name.to_string(), size.parse().ok()?)))
        .collect()
}

/// `-Si` blocks: each name's repository and installed bytes. A name in several repos keeps the
/// first, the one `-S` installs.
fn parse_info(text: &str) -> HashMap<String, (String, i64)> {
    let mut info = HashMap::new();
    for block in text.split("\n\n") {
        let field = |key: &str| {
            block.lines().find_map(|line| {
                let (name, value) = line.split_once(" : ")?;
                (name.trim_end() == key).then(|| value.trim())
            })
        };
        let (Some(repository), Some(name)) = (field("Repository"), field("Name")) else { continue };
        let size = field("Installed Size").and_then(parse_size).unwrap_or_default();
        info.entry(name.to_string()).or_insert((repository.to_string(), size));
    }
    info
}

/// pacman's `9820.16 KiB` or `50.66 MiB`: two decimals, so up to ~5 KiB off at MiB.
fn parse_size(text: &str) -> Option<i64> {
    let (value, unit) = text.split_once(' ')?;
    let power = ["B", "KiB", "MiB", "GiB", "TiB"].iter().position(|known| *known == unit)?;
    Some((value.parse::<f64>().ok()? * 1024_f64.powi(power as i32)).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_1_is_an_empty_answer_unless_stderr_has_more_than_warnings() {
        assert!(!failed(Some(1), ""));
        assert!(!failed(Some(1), "warning: config file /etc/pacman.conf, line 9: directive 'Foo' not recognized.\n"));
        assert!(failed(Some(1), "error: config file /etc/pacman.conf could not be read: No such file or directory\n"));
        assert!(failed(Some(2), ""));
        assert!(failed(None, ""));
    }

    #[test]
    fn upgrades_are_read() {
        let text = "linux 6.9.1-1 -> 6.9.2-1\nmesa 1:24.1.0-1 -> 1:24.1.1-1\n";
        assert_eq!(
            parse_upgrades(text),
            [("linux", "6.9.1-1", "6.9.2-1"), ("mesa", "1:24.1.0-1", "1:24.1.1-1")].map(|(name, old, new)| (
                name.to_string(),
                old.to_string(),
                new.to_string()
            ))
        );
    }
}
