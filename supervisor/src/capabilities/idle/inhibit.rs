//! Inhibit half of `mantle.idle` (ADR-0032): login1 `Inhibit` on the existing system bus, with
//! per-holder refcounts, a hand-written proxy, and shared fd state.

use std::collections::{BTreeMap, HashMap};

use super::state::IdleInhibitor;

fn total(counts: &HashMap<u32, u32>) -> u32 {
    counts.values().sum()
}

/// `idle:inhibit(reason)`'s refcount half: increments `generation_id`.
pub fn apply_inhibit(counts: &mut HashMap<u32, u32>, generation_id: u32) {
    *counts.entry(generation_id).or_insert(0) += 1;
}

/// `idle:release_inhibit()` decrements `generation_id`; true (close the fd) only when the
/// global total reaches zero. Releasing an empty generation is a silent `saturating_sub` no-op.
pub fn apply_release_inhibit(counts: &mut HashMap<u32, u32>, generation_id: u32) -> bool {
    let total_before = total(counts);
    if let Some(count) = counts.get_mut(&generation_id) {
        *count = count.saturating_sub(1);
    }
    let total_after = total(counts);
    total_before > 0 && total_after == 0
}

/// Inhibit half of `reset_registrations` (ADR-0006/ADR-0032): zero `generation_id`'s count;
/// close the fd when the global total reaches zero, so a crashed last holder releases it.
pub fn cleanup_generation_inhibit(counts: &mut HashMap<u32, u32>, generation_id: u32) -> bool {
    let total_before = total(counts);
    counts.remove(&generation_id);
    let total_after = total(counts);
    total_before > 0 && total_after == 0
}

/// ADR-0032 fixes `what`/`who`/`mode`; only `mode = "block"` stops systemd's auto-suspend-on-idle,
/// while `delay` merely postpones it.
pub(crate) const INHIBIT_WHAT: &str = "idle";
pub(crate) const SLEEP_INHIBIT_WHAT: &str = "sleep";
pub(crate) const INHIBIT_MODE: &str = "block";

pub(crate) struct InhibitState {
    /// Refcount per holder: config generations (for `idle`), plus `bus::BUS_HOLDER` for every session
    /// D-Bus client together. Only the global total decides the fd.
    pub(crate) counts: HashMap<u32, u32>,
    /// Live session-bus holds by cookie: the peer that asked, and what it said. Beside `counts`
    /// under one lock, so the roster and the refcount cannot drift. Ordered, so a drawn roster
    /// keeps its order between pushes.
    pub(crate) holds: BTreeMap<u32, (String, IdleInhibitor)>,
    pub(crate) next_cookie: u32,
    pub(crate) fd: Option<zbus::zvariant::OwnedFd>,
}

impl Default for InhibitState {
    fn default() -> Self {
        Self { counts: HashMap::new(), holds: BTreeMap::new(), next_cookie: 1, fd: None }
    }
}

pub(crate) struct LiveInhibit {
    /// Existing Supervisor system-bus connection. `Login1ManagerProxy` is built fresh per
    /// `open_shared_fd` call; caching would make one startup failure permanent.
    pub(crate) system_bus: zbus::Connection,
    pub(crate) what: &'static str,
    /// `tokio::sync::Mutex`: refcount decision, D-Bus call, and `fd` write are one critical section
    /// held across `.await`, which `std::sync::Mutex` cannot do.
    pub(crate) state: tokio::sync::Mutex<InhibitState>,
}

impl LiveInhibit {
    pub(crate) fn new(system_bus: zbus::Connection, what: &'static str) -> Self {
        Self { system_bus, what, state: tokio::sync::Mutex::default() }
    }
}

#[cfg(test)]
pub(in crate::capabilities::idle) mod tests {
    use crate::capabilities::logind::INHIBIT_WHO;

    /// logind's `BlockInhibited`, its holders a foreign idle hold, this shell's own idle hold, a
    /// sleep block hold, and a sleep delay hold. Interior mutability on `blocked` lets a test emit
    /// a `BlockInhibited` change.
    pub(in crate::capabilities::idle) struct HeldLogind {
        pub(in crate::capabilities::idle) blocked: std::sync::Mutex<&'static str>,
        pub(in crate::capabilities::idle) fail_list: std::sync::atomic::AtomicBool,
    }

    impl HeldLogind {
        pub(in crate::capabilities::idle) fn new(blocked: &'static str) -> Self {
            Self { blocked: std::sync::Mutex::new(blocked), fail_list: std::sync::atomic::AtomicBool::new(false) }
        }
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl HeldLogind {
        #[zbus(property, name = "BlockInhibited")]
        fn block_inhibited(&self) -> String {
            (*self.blocked.lock().expect("mutex poisoned")).into()
        }

        #[zbus(name = "ListInhibitors")]
        fn list_inhibitors(&self) -> zbus::fdo::Result<Vec<crate::capabilities::logind::InhibitorRow>> {
            if self.fail_list.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(zbus::fdo::Error::Failed("list unavailable".into()));
            }
            let row = |what: &str, who: &str, why: &str, mode: &str| {
                (what.into(), who.into(), why.into(), mode.into(), 1000, 42)
            };
            Ok(vec![
                row("idle", "mpv", "Playing video", "block"),
                row("idle", INHIBIT_WHO, "Playing video", "block"),
                row("sleep", "backup", "Backing up", "block"),
                row("sleep", INHIBIT_WHO, "Lock the screen before sleep", "delay"),
            ])
        }
    }
}
