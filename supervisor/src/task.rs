//! The Supervisor's `tokio::spawn`.

use std::pin::Pin;
use tokio::task::JoinHandle;

/// A task ended when this is dropped: dropping a `JoinHandle` alone leaves it running.
pub(crate) struct AbortOnDrop(pub(crate) JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// [`tokio::spawn`] with the future's type erased. Tokio compiles its task code once per future type
/// it is given, and the Supervisor spawns over a hundred.
pub(crate) fn spawn(future: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
    let future: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(future);
    tokio::spawn(future)
}
