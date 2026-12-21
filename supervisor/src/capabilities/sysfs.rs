//! sysfs attribute reads and udev watches.

use std::path::Path;

/// Reads and trims a sysfs attribute under `entry_dir`; missing or unreadable means absent.
pub fn read_attr(entry_dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(entry_dir.join(name)).ok().map(|text| text.trim().to_string())
}

/// [`read_attr`] parsed as `T`; absent and unparsable both mean `None`.
pub fn read_parsed<T: std::str::FromStr>(entry_dir: &Path, name: &str) -> Option<T> {
    read_attr(entry_dir, name)?.parse().ok()
}

/// A udev watch on `subsystem`, readable on its uevents.
pub(crate) fn udev_watch(subsystem: &str) -> std::io::Result<tokio::io::unix::AsyncFd<udev::MonitorSocket>> {
    let socket = udev::MonitorBuilder::new()?.match_subsystem(subsystem)?.listen()?;
    // SAFETY: the AsyncFd owns the socket, so its fd stays open and unchanged until the AsyncFd drops.
    Ok(unsafe { tokio::io::unix::AsyncFd::register(socket) }?)
}
