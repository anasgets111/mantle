//! The one store-and-wake step every polled capability state goes through.

use std::sync::Mutex;

use tokio::sync::mpsc::UnboundedSender;

/// Stores `next` and wakes `main.rs` when it differs from `state`, as [`update`] does.
pub(super) fn publish<S: PartialEq>(state: &Mutex<S>, events: &UnboundedSender<()>, next: S) -> bool {
    update(state, events, |current| replace(current, next))
}

/// Runs `write` on the state and wakes `main.rs` when it reports a change: every wake costs the
/// Renderer a whole re-resolve (ADR-0044 decision 2). `false` once the receiver is gone, so a reader
/// loop can stop. The lock drops before the send: the receiver hydrates a snapshot and must never
/// wait on a task's mutex to do it.
pub(super) fn update<S>(state: &Mutex<S>, events: &UnboundedSender<()>, write: impl FnOnce(&mut S) -> bool) -> bool {
    let changed = write(&mut state.lock().expect("capability state mutex poisoned"));
    if changed { events.send(()).is_ok() } else { !events.is_closed() }
}

/// Stores `next` in one field and reports whether it differed.
pub(super) fn replace<T: PartialEq>(slot: &mut T, next: T) -> bool {
    std::mem::replace(slot, next) != *slot
}
