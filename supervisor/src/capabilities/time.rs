//! Reconnect backoff, optional deadlines and wall-clock seconds shared across capabilities.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Reconnect backoff shared by the PipeWire mixer and the compositor event readers.
// ponytail: polls 1 s doubling to 30 s; a watch on the socket would reconnect at once.
pub const RETRY_FIRST: Duration = Duration::from_secs(1);
pub const RETRY_MAX: Duration = Duration::from_secs(30);
/// A connection that lasted this long resets the backoff; a daemon crashing sooner keeps backing off.
pub const STABLE: Duration = Duration::from_secs(10);

/// The reconnect delay after waiting `delay`: doubled, capped at [`RETRY_MAX`].
pub fn next_delay(delay: Duration) -> Duration {
    (delay * 2).min(RETRY_MAX)
}

/// Sleeps until `deadline`, or forever without one.
pub async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Seconds since the Unix epoch at `now`, or 0 before it.
pub fn epoch_seconds(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs() as i64).unwrap_or(0)
}
