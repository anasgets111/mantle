//! The one store-and-wake step every polled capability state goes through.

use std::sync::Mutex;

use tokio::sync::mpsc::UnboundedSender;

/// Stores `next` and wakes `main.rs` when it differs from `state`; `false` once the receiver is
/// gone, so a reader loop can stop. The lock drops before the send: the receiver hydrates a
/// snapshot and must never wait on a task's mutex to do it.
pub(super) fn publish<S: PartialEq>(state: &Mutex<S>, events: &UnboundedSender<()>, next: S) -> bool {
    let mut current = state.lock().expect("capability state mutex poisoned");
    if *current == next {
        return !events.is_closed();
    }
    *current = next;
    drop(current);
    events.send(()).is_ok()
}
