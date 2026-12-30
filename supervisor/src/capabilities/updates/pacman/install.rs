//! Progress from pacman's C-locale package operations and transaction summaries.
//! A missed line affects only UI progress; success comes from the exit status.

use super::super::backend::InstallStep;

const OPERATIONS: [&str; 5] = ["installing ", "upgrading ", "reinstalling ", "downgrading ", "removing "];

/// `upgrading linux...` is the next step. Only the summary before it has a count, which includes
/// removals: without a terminal pacman numbers no package.
pub fn parse_install_step(progress: &mut InstallStep, line: &str) -> bool {
    // `Package (` heads the table `VerbosePkgLists` prints instead of the `Packages (` list.
    if let Some(rest) = line.strip_prefix("Packages (").or_else(|| line.strip_prefix("Package (")) {
        let total = rest.split_once(')').and_then(|(total, _)| total.parse().ok()).unwrap_or_default();
        *progress = InstallStep { total, ..InstallStep::default() };
        return false;
    }
    let operation = OPERATIONS.iter().find_map(|operation| line.strip_prefix(operation));
    // A space means a sentence from a scriptlet or a build, not a package.
    let Some(package) = operation.and_then(|rest| rest.strip_suffix("...")).filter(|name| !name.contains(' ')) else {
        return false;
    };
    progress.current = (progress.current + 1).min(progress.total);
    progress.package = package.to_string();
    true
}
