//! Lock before sleep (ADR-0385): a logind `sleep` delay inhibitor, so a suspend waits until the
//! lock screen is on the glass. `main.rs` starts it at boot and it runs for the Supervisor's
//! lifetime; a config that cannot lock releases the delay as soon as its Renderer says so.

use std::pin::pin;
use std::time::Duration;

use futures_util::StreamExt;
use shared::warn;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::capabilities::logind::{INHIBIT_WHO, Login1ManagerProxy};
use crate::capabilities::time::{RETRY_FIRST, next_delay, sleep_until_opt};

/// Longest a suspend waits for the lock, under logind's default `InhibitDelayMaxSec` of 5 s.
pub const LOCK_BEFORE_SLEEP: Duration = Duration::from_secs(3);

pub enum SleepEvent {
    Prepare(oneshot::Sender<()>),
    Resume,
}

/// Takes a delay, then answers each `PrepareForSleep`. Sleep sends `main.rs` a lock request and
/// closes the delay when it answers or `bound` passes; resume takes a fresh delay. A refused delay
/// is asked for again after 1 s, doubling to 30 s, and on resume; until logind grants one, sleep still asks
/// for the lock, which may land only on resume.
pub async fn delay_sleep_until_locked(
    system_bus: zbus::Connection,
    events: UnboundedSender<SleepEvent>,
    bound: Duration,
) {
    let manager = match Login1ManagerProxy::new(&system_bus).await {
        Ok(manager) => manager,
        Err(err) => return warn!("logind is unreachable, so a suspend will not wait for the lock: {err}"),
    };
    let mut sleeps = match manager.receive_prepare_for_sleep().await {
        Ok(sleeps) => sleeps,
        Err(err) => return warn!("failed to subscribe to logind's PrepareForSleep, so a suspend will not lock: {err}"),
    };
    let mut delay = None;
    let mut wait = RETRY_FIRST;
    // Waits for ever while a delay is held or the system sleeps.
    let mut asking = pin!(ask(&manager, Some(Instant::now())));
    // ponytail: a `PrepareForSleep(false)` lost to a logind restart leaves lock authentication
    // paused until the next resume, and a dropped system bus ends this loop, leaving it paused for
    // good. Upgrade: read `PreparingForSleep` when logind's name gets an owner again.
    loop {
        let signal = tokio::select! {
            signal = sleeps.next() => signal,
            taken = &mut asking => {
                let again = match taken {
                    Ok(taken) => {
                        delay = Some(taken);
                        None
                    }
                    Err(err) => {
                        // Once per boot or resume, not per retry.
                        if wait == RETRY_FIRST {
                            warn!(
                                "logind refused a sleep delay, so a suspend may not wait for the lock; retrying: {err}"
                            );
                        }
                        let at = Instant::now() + wait;
                        wait = next_delay(wait);
                        Some(at)
                    }
                };
                asking.set(ask(&manager, again));
                continue;
            }
        };
        let Some(signal) = signal else { return };
        let Ok(args) = signal.args() else { continue };
        if !args.start {
            if events.send(SleepEvent::Resume).is_err() {
                return;
            }
            wait = RETRY_FIRST;
            asking.set(ask(&manager, Some(Instant::now())));
            continue;
        }
        let (locked_tx, locked) = oneshot::channel();
        if events.send(SleepEvent::Prepare(locked_tx)).is_err() {
            return; // main is gone.
        }
        if tokio::time::timeout(bound, locked).await.is_err() {
            warn!("the lock was not up {bound:?} after logind announced sleep; letting the suspend go ahead");
        }
        // Only now: a delay granted as the sleep began is held by the unread answer.
        asking.set(ask(&manager, None));
        drop(delay.take());
    }
}

/// Asks logind for a delay at `at`, or never.
async fn ask(manager: &Login1ManagerProxy<'_>, at: Option<Instant>) -> zbus::Result<zbus::zvariant::OwnedFd> {
    sleep_until_opt(at).await;
    manager.inhibit("sleep", INHIBIT_WHO, "Lock the screen before sleep", "delay").await
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::*;
    use crate::capabilities::test_support::{p2p_pair_serving, poll_until, within};

    type Inhibited = ((String, String, String, String), std::io::PipeReader);
    type Requests = UnboundedReceiver<SleepEvent>;

    async fn prepare(requests: &mut Requests) -> oneshot::Sender<()> {
        let Some(SleepEvent::Prepare(locked)) = within(requests.recv()).await else {
            panic!("sleep asks for a lock");
        };
        locked
    }

    /// logind refusing the first `refusals` asks, as it does while polkit restarts, then granting. A
    /// refused ask reaches the test too, its lock already closed.
    struct StubLogind {
        refusals: u32,
        calls: UnboundedSender<Inhibited>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl StubLogind {
        fn inhibit(
            &mut self,
            what: String,
            who: String,
            why: String,
            mode: String,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            let (lock, held) = std::io::pipe().expect("a pipe to stand in for the lock");
            let _ = self.calls.send(((what, who, why, mode), lock));
            if self.refusals > 0 {
                self.refusals -= 1;
                return Err(zbus::fdo::Error::AccessDenied("refused".into()));
            }
            Ok(std::os::fd::OwnedFd::from(held).into())
        }
    }

    /// A stub logind and the guard running against it with a bound no test reaches.
    async fn guard(refusals: u32) -> (zbus::Connection, UnboundedReceiver<Inhibited>, Requests) {
        let (calls_tx, calls) = unbounded_channel();
        let stub = StubLogind { refusals, calls: calls_tx };
        let (system_bus, logind) = p2p_pair_serving(|peer| peer.serve_at("/org/freedesktop/login1", stub)).await;
        let (requests_tx, requests) = unbounded_channel();
        tokio::spawn(delay_sleep_until_locked(system_bus, requests_tx, Duration::from_secs(60)));
        (logind, calls, requests)
    }

    async fn sleep(logind: &zbus::Connection, start: bool) {
        logind
            .emit_signal(
                None::<&str>,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &start,
            )
            .await
            .expect("emit PrepareForSleep");
    }

    /// A delay taken with the expected arguments; its read end, non-blocking for [`held`].
    async fn delay(calls: &mut UnboundedReceiver<Inhibited>) -> std::io::PipeReader {
        let ((what, who, _, mode), lock) = within(calls.recv()).await.expect("logind was asked for a delay");
        assert_eq!((what.as_str(), who.as_str(), mode.as_str()), ("sleep", "mantle", "delay"));
        nix::fcntl::fcntl(&lock, nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK)).unwrap();
        lock
    }

    /// The read end blocks while any write end is open and reads EOF once logind would see it closed.
    fn held(lock: &std::io::PipeReader) -> bool {
        match (&*lock).read(&mut [0]) {
            Ok(0) => false,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => true,
            other => panic!("nothing writes to the delay: {other:?}"),
        }
    }

    async fn released(lock: &std::io::PipeReader) {
        poll_until(|| (!held(lock)).then_some(())).await;
    }

    #[tokio::test]
    async fn sleep_holds_the_delay_until_the_lock_is_up_and_resume_takes_a_fresh_one() {
        let (logind, mut calls, mut requests) = guard(0).await;
        let lock = delay(&mut calls).await;

        sleep(&logind, true).await;
        let locked = prepare(&mut requests).await;
        assert!(held(&lock), "suspend must wait for the lock");
        locked.send(()).unwrap();
        released(&lock).await;

        sleep(&logind, false).await;
        assert!(matches!(within(requests.recv()).await, Some(SleepEvent::Resume)));
        let lock = delay(&mut calls).await;
        assert!(held(&lock), "the next sleep must wait too");
    }

    #[tokio::test]
    async fn a_refused_delay_still_locks_on_sleep() {
        let (logind, mut calls, mut requests) = guard(u32::MAX).await;
        released(&delay(&mut calls).await).await;

        for _ in 0..2 {
            sleep(&logind, true).await;
            prepare(&mut requests).await.send(()).unwrap();
            sleep(&logind, false).await;
            assert!(matches!(within(requests.recv()).await, Some(SleepEvent::Resume)));
        }
    }

    /// logind that never answers an ask, as while polkit hangs.
    struct Hung(UnboundedSender<()>);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Hung {
        async fn inhibit(&self, _what: &str, _who: &str, _why: &str, _mode: &str) -> zbus::zvariant::OwnedFd {
            let _ = self.0.send(());
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn sleep_locks_while_an_ask_goes_unanswered() {
        let (asked_tx, mut asked) = unbounded_channel();
        let (system_bus, logind) =
            p2p_pair_serving(|peer| peer.serve_at("/org/freedesktop/login1", Hung(asked_tx))).await;
        let (requests_tx, mut requests) = unbounded_channel();
        tokio::spawn(delay_sleep_until_locked(system_bus, requests_tx, Duration::from_secs(60)));
        within(asked.recv()).await.expect("logind was asked for a delay");

        sleep(&logind, true).await;
        prepare(&mut requests).await;
    }

    #[tokio::test]
    async fn a_refused_delay_is_asked_for_again_before_the_next_sleep() {
        let (logind, mut calls, mut requests) = guard(1).await;
        released(&delay(&mut calls).await).await;
        let lock = delay(&mut calls).await;

        sleep(&logind, true).await;
        let locked = prepare(&mut requests).await;
        assert!(held(&lock), "suspend must wait for the lock");
        locked.send(()).unwrap();
        released(&lock).await;
    }
}
