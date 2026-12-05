//! One eventfd wakes the Wayland thread's poll (ADR-0124). Poll blocks on the connection and this
//! fd with no timeout; the socket thread writes after each handed-over frame and decode workers
//! after each result. The loop runs when work exists, not 66 times per second on a 15ms timer.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::Arc;
use std::time::Duration;

use nix::poll::PollTimeout;
use nix::sys::eventfd::{EfdFlags, EventFd};

/// Cloneable handle on the shared fd.
#[derive(Clone)]
pub struct Waker(Arc<EventFd>);

impl Waker {
    pub fn new() -> io::Result<Self> {
        Ok(Waker(Arc::new(EventFd::from_flags(EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)?)))
    }

    /// Makes the fd readable until [`Waker::drain`]. Eventfd counts accumulate, so a burst is one
    /// pending wakeup. `EAGAIN` means poll is already due.
    pub fn wake(&self) {
        let _ = self.0.write(1);
    }

    /// Clears the count so the next `poll` blocks. Called after wakeup, before servicing the turn,
    /// so a wake during that turn is not lost. Empty is `EAGAIN`.
    pub fn drain(&self) {
        let _ = self.0.read();
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Poll timeout for `remaining`, rounded up: truncating the last fraction of a wait to 0 ms makes
/// poll return at once, and the caller spins until the deadline. Overflow waits without a timeout.
pub fn poll_timeout(remaining: Duration) -> PollTimeout {
    PollTimeout::try_from(remaining.as_micros().div_ceil(1000)).unwrap_or(PollTimeout::NONE)
}
