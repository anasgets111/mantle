//! The Supervisor's `tokio::spawn`.

use std::pin::Pin;
use tokio::task::JoinHandle;

/// [`tokio::spawn`] with the future's type erased. Tokio compiles its task code once per future type
/// it is given, and the Supervisor spawns over a hundred.
pub(crate) fn spawn(future: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
    let future: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(future);
    tokio::spawn(future)
}
