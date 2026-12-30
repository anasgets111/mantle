//! Repo half of the pacman check (ADR-0428). `checkupdates` syncs the repo dbs into a private db
//! root, as pacman itself, and lists the upgrades; `pacman` then reads download sizes and repositories there.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use shared::state::updates::UpdateCandidate;

use super::super::backend::{SYNC_TIMEOUT, nonzero, run, run_for};
use super::Programs;

/// Syncs `db_path` and lists what an upgrade would bring in from the repos. Two shells may sync at
/// once: pacman's lock in `db_path` fails one check, and `checkupdates` removes that lock as it exits,
/// so a stale one fails only one too. Either is retried on the failed-check backoff.
pub fn outdated(programs: &Programs, db_path: &Path) -> Result<Vec<UpdateCandidate>, String> {
    let listed = run_for(
        Command::new(programs.checkupdates).arg("--nocolor").env("CHECKUPDATES_DB", db_path).stdin(Stdio::null()),
        // 2 means no updates.
        |code, _| !matches!(code, Some(0 | 2)),
        SYNC_TIMEOUT,
    )
    // Its makepkg-style banner, not part of the reason.
    .map_err(|err| err.replace("==> ERROR: ", ""))?;
    let upgrades = parse_upgrades(&listed);
    if upgrades.is_empty() {
        return Ok(Vec::new());
    }
    // `-Sp` sizes the download as pacman would, `0` once cached.
    let sources = run(
        Command::new(programs.pacman)
            .arg("--dbpath")
            .arg(db_path)
            .args(["--color", "never", "-Sddp", "--print-format", "%n %s %r"])
            .args(upgrades.iter().map(|(name, _, _)| name)),
        nonzero,
    )?;
    let sources = parse_sources(&sources);
    Ok(upgrades
        .into_iter()
        .map(|(name, old_version, new_version)| {
            let (download_size, repository) = sources.get(name.as_str()).copied().unwrap_or_default();
            UpdateCandidate { download_size, repository: repository.to_string(), name, old_version, new_version }
        })
        .collect())
}

/// `name old -> new` lines, as `checkupdates` and the AUR helpers print them. A trailing tag is
/// yay's age (`[61d18h]`) or paru's `[ignored]`, whose package `-Syu` will not take.
pub fn parse_upgrades(text: &str) -> Vec<(String, String, String)> {
    text.lines()
        .filter(|line| !line.ends_with("[ignored]"))
        .filter_map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [name, old, "->", new] | [name, old, "->", new, _] => {
                Some((name.to_string(), old.to_string(), new.to_string()))
            }
            _ => None,
        })
        .collect()
}

/// `--print-format '%n %s %r'` lines: each name's download bytes and repository.
fn parse_sources(text: &str) -> HashMap<&str, (i64, &str)> {
    text.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(' ')?;
            let (size, repository) = rest.split_once(' ')?;
            Some((name, (size.parse().ok()?, repository)))
        })
        .collect()
}
