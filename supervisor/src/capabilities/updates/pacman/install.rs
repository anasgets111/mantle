//! Progress from pacman's C-locale package operations and transaction summaries.
//! A missed line affects only UI progress; success comes from the exit status.

use super::super::backend::InstallStep;

/// Summary totals include removals as well as additions. Numbered lines supply their own counts.
pub fn parse_install_step(progress: &mut InstallStep, line: &str) -> bool {
    parse(progress, line).is_some()
}

fn parse(progress: &mut InstallStep, line: &str) -> Option<()> {
    let line = line.trim();
    // `Package (` heads the table `VerbosePkgLists` prints instead of the `Packages (` list.
    if let Some(rest) = line.strip_prefix("Packages (").or_else(|| line.strip_prefix("Package (")) {
        *progress = InstallStep::default();
        let (total, rest) = rest.split_once(')')?;
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        progress.total = total.parse().ok()?;
        return None;
    }
    let (counts, rest) = if let Some(rest) = line.strip_prefix('(') {
        let (counts, rest) = rest.split_once(')')?;
        let (current, total) = counts.split_once('/')?;
        let current: u32 = current.trim().parse().ok()?;
        let total: u32 = total.trim().parse().ok()?;
        if current == 0 || current > total {
            return None;
        }
        (Some((current, total)), rest.trim())
    } else {
        (None, line)
    };
    let rest = rest
        .strip_prefix("installing ")
        .or_else(|| rest.strip_prefix("upgrading "))
        .or_else(|| rest.strip_prefix("reinstalling "))
        .or_else(|| rest.strip_prefix("downgrading "))
        .or_else(|| rest.strip_prefix("removing "))?;
    let package = if counts.is_some() {
        rest.split_whitespace().next()?.trim_end_matches("...")
    } else {
        rest.strip_suffix("...")?
    };
    if package.is_empty() || !package.bytes().all(|c| c.is_ascii_alphanumeric() || b"@._+-".contains(&c)) {
        return None;
    }
    if let Some((current, total)) = counts {
        progress.current = current;
        progress.total = total;
    } else if package != progress.package {
        progress.current = progress.current.saturating_add(1).min(progress.total);
    }
    progress.package = package.to_string();
    Some(())
}
