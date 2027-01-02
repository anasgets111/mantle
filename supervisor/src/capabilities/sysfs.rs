//! sysfs and procfs reads, and udev watches.

use std::path::Path;

/// Reads and trims a sysfs attribute under `entry_dir`; missing or unreadable means absent.
pub fn read_attr(entry_dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(entry_dir.join(name)).ok().map(|text| text.trim().to_string())
}

/// [`read_attr`] parsed as `T`; absent and unparsable both mean `None`.
pub fn read_parsed<T: std::str::FromStr>(entry_dir: &Path, name: &str) -> Option<T> {
    read_attr(entry_dir, name)?.parse().ok()
}

/// Reads `<proc_root>/<pid>/comm`, a process's name (ADR-0034).
pub fn read_comm(proc_root: &Path, pid: u32) -> Option<String> {
    std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm")).ok().map(|text| text.trim_end().to_string())
}

/// The `PPid` of `<proc_root>/<pid>/status`.
pub fn read_parent(proc_root: &Path, pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    status.lines().find_map(|line| line.strip_prefix("PPid:"))?.trim().parse().ok()
}

/// A udev watch on `subsystems`, readable on their uevents.
pub(crate) fn udev_watch(subsystems: &[&str]) -> std::io::Result<tokio::io::unix::AsyncFd<udev::MonitorSocket>> {
    let builder = udev::MonitorBuilder::new()?;
    let socket =
        subsystems.iter().try_fold(builder, |builder, subsystem| builder.match_subsystem(subsystem))?.listen()?;
    // SAFETY: the AsyncFd owns the socket, so its fd stays open and unchanged until the AsyncFd drops.
    Ok(unsafe { tokio::io::unix::AsyncFd::register(socket) }?)
}
