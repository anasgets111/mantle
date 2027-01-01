//! logind bridge for `mantle.lock` (ADR-0138): `loginctl lock-session` in, `LockedHint` out.
//!
//! `loginctl lock-session` calls `org.freedesktop.login1.Manager.LockSession`, making logind emit
//! `Lock` on this session's object. Ignoring it breaks `systemd-lock-handler`,
//! `xdg-desktop-portal`, `swayidle -l`, and keybinds using `loginctl lock-session`.
//!
//! The reverse direction is `Session.SetLockedHint`, reported by `loginctl show-session` as
//! `LockedHint` and read by greeters/session scripts. Only the session owner may set it; this
//! process is that owner.
//!
//! `Unlock` is logged and dropped. ADR-0042 permits only successful PAM authentication to lift a
//! lock; honouring it would let any bus caller bypass PAM. The way back in remains the password
//! prompt or a VT switch.
//!
//! Without logind both halves wait for it, logged once; the shell still locks when its config asks.

use std::sync::Mutex;

use futures_util::StreamExt;
use shared::{error, warn};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Notify, watch};

use crate::capabilities::logind::{Login1SessionProxy, resolve_session_path};
use crate::capabilities::time::{RETRY_FIRST, next_delay};
use crate::capabilities::{bind, sent_by_owner};

const LOGIND: &str = "org.freedesktop.login1";

/// Most signals kept while the session is unknown, one per session, sender and kind.
const MAX_HEARD: usize = 256;

/// logind session bridge. Holds the hint sender; both directions run as spawned tasks.
pub struct SessionBridge {
    hints: watch::Sender<bool>,
}

impl SessionBridge {
    /// Returns at once and finds the session in a task, so a logind that does not answer cannot hold
    /// the first Renderer or the loop. `()` on `lock_requests` means logind requested a lock;
    /// `main.rs` decides.
    pub fn new(connection: zbus::Connection, lock_requests: UnboundedSender<()>) -> Self {
        let (hints, hints_rx) = watch::channel(false);
        crate::task::spawn(run(connection, lock_requests, hints_rx));
        Self { hints }
    }

    /// Tells logind whether the screen is locked; the latest value waits for a logind that is not
    /// answering. Fire-and-forget: other software reads `LockedHint`, but this shell's lock path
    /// does not depend on setting it.
    pub fn publish_locked_hint(&self, locked: bool) {
        self.hints.send_replace(locked);
    }
}

/// Reads logind's signals for as long as the bus lives, with all that waits on the bus beside it:
/// zbus blocks the whole connection on a stream with 64 unread. Subscribed before the session is
/// known, because a logind catching up after a stall sends a queued `Lock` right behind its answer.
async fn run(connection: zbus::Connection, lock_requests: UnboundedSender<()>, hints: watch::Receiver<bool>) {
    let mut signals = match session_signals(&connection).await {
        Ok(signals) => signals,
        Err(err) => return warn!("failed to subscribe to logind's signals; lock-session will not reach us: {err}"),
    };
    let (heard, arrived) = (Mutex::new(Vec::new()), Notify::new());
    let read = async {
        while let Some(Ok(signal)) = signals.next().await {
            keep(&mut heard.lock().expect("mutex poisoned"), signal);
            arrived.notify_one();
        }
    };
    let act = async {
        let session = find_session(&connection).await;
        crate::task::spawn(publish_locked_hints(session.clone(), hints));
        loop {
            let batch = std::mem::take(&mut *heard.lock().expect("mutex poisoned"));
            for signal in batch {
                let header = signal.header();
                // The owner is asked for each time, so a restarted logind's new unique name counts.
                if header.path() != Some(session.inner().path()) || !sent_by_owner(&connection, &header, LOGIND).await {
                    continue;
                }
                if header.member().is_some_and(|member| member == "Lock") {
                    let _ = lock_requests.send(());
                } else {
                    error!(
                        "logind asked for an unlock; refusing. Only a successful password authentication lifts a \
                         lock here (ADR-0042), so the way back in is the prompt or a VT switch"
                    );
                }
            }
            arrived.notified().await;
        }
    };
    tokio::select! {
        () = read => {}
        () = act => {}
    }
}

/// logind's `Lock` and `Unlock` for every session. Any process can send one here directly, so a
/// reader checks the sender.
async fn session_signals(connection: &zbus::Connection) -> zbus::Result<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIND)?
        .interface("org.freedesktop.login1.Session")?
        .build();
    zbus::MessageStream::for_match_rule(rule, connection, None).await
}

/// Adds a `Lock` or `Unlock` to `heard` unless the same one waits there already.
fn keep(heard: &mut Vec<zbus::Message>, signal: zbus::Message) {
    let header = signal.header();
    let same = |kept: &zbus::Message| {
        let kept = kept.header();
        (kept.path(), kept.sender(), kept.member()) == (header.path(), header.sender(), header.member())
    };
    let known = header.member().is_some_and(|member| member == "Lock" || member == "Unlock");
    if known && heard.len() < MAX_HEARD && !heard.iter().any(same) {
        heard.push(signal.clone());
    }
}

/// This process's session, asked for until logind names it.
async fn find_session(connection: &zbus::Connection) -> Login1SessionProxy<'static> {
    let env_id = std::env::var("XDG_SESSION_ID").ok();
    let mut wait = RETRY_FIRST;
    loop {
        let found = async {
            let path = resolve_session_path(connection, env_id.as_deref()).await?;
            bind(connection, path).await.map_err(|err| err.to_string())
        };
        match found.await {
            Ok(session) => return session,
            // Once, not per retry.
            Err(why) if wait == RETRY_FIRST => warn!(
                "could not resolve this process's logind session ({why}); retrying. Until then `loginctl \
                 lock-session` does not reach the shell and LockedHint is not published"
            ),
            Err(_) => {}
        }
        tokio::time::sleep(wait).await;
        wait = next_delay(wait);
    }
}

/// Writes the newest hint through. One task serializes changes; per-change tasks could race and
/// leave logind reporting the opposite of what is on the glass.
async fn publish_locked_hints(session: Login1SessionProxy<'static>, mut hints: watch::Receiver<bool>) {
    while hints.changed().await.is_ok() {
        let locked = *hints.borrow_and_update();
        if let Err(err) = session.set_locked_hint(locked).await {
            warn!("failed to publish LockedHint={locked} to logind: {err}");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use zbus::zvariant::OwnedObjectPath;

    use super::*;
    use crate::capabilities::test_support::{PrivateBus, p2p_pair_serving, private_bus, within};

    const SESSION: &str = "/org/freedesktop/login1/session/c7";

    /// logind's Manager, naming one session for any id.
    struct Manager;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        fn get_session(&self, _id: &str) -> OwnedObjectPath {
            OwnedObjectPath::try_from(SESSION).unwrap()
        }
    }

    /// A Manager that reports each `GetSession`, refuses the first `refusals` and answers the rest
    /// only once told to.
    pub(crate) struct StalledManager {
        pub(crate) asked: UnboundedSender<()>,
        pub(crate) refusals: u32,
        pub(crate) answer: std::sync::Arc<Notify>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl StalledManager {
        async fn get_session(&mut self, _id: &str) -> zbus::fdo::Result<OwnedObjectPath> {
            self.asked.send(()).unwrap();
            if self.refusals > 0 {
                self.refusals -= 1;
                return Err(zbus::fdo::Error::Failed("not yet".into()));
            }
            self.answer.notified().await;
            Ok(OwnedObjectPath::try_from(SESSION).unwrap())
        }
    }

    /// The session object, forwarding each `SetLockedHint`.
    struct Session(UnboundedSender<bool>);

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl Session {
        fn set_locked_hint(&self, locked: bool) {
            self.0.send(locked).unwrap();
        }
    }

    /// Connects a `SessionBridge` to an in-process stub logind session and returns hint changes.
    pub(crate) async fn test_bridge()
    -> (SessionBridge, UnboundedReceiver<bool>, UnboundedReceiver<()>, zbus::Connection) {
        let (hints_tx, hints) = unbounded_channel();
        let (connection, peer) = p2p_pair_serving(|peer| {
            peer.serve_at("/org/freedesktop/login1", Manager)?.serve_at(SESSION, Session(hints_tx))
        })
        .await;
        let (lock_tx, lock_requests) = unbounded_channel();
        let bridge = SessionBridge::new(connection, lock_tx);
        (bridge, hints, lock_requests, peer)
    }

    /// A bridge on a bus whose logind refuses `refusals` lookups, then stalls until `answer`.
    struct Stalled {
        bus: PrivateBus,
        logind: zbus::Connection,
        connection: zbus::Connection,
        bridge: SessionBridge,
        asked: UnboundedReceiver<()>,
        answer: std::sync::Arc<Notify>,
        hints: UnboundedReceiver<bool>,
        lock_requests: UnboundedReceiver<()>,
    }

    async fn stalled(refusals: u32) -> Stalled {
        let ((hints_tx, hints), (asked_tx, asked)) = (unbounded_channel(), unbounded_channel());
        let answer = std::sync::Arc::new(Notify::new());
        let manager = StalledManager { asked: asked_tx, refusals, answer: answer.clone() };
        let bus = private_bus().await;
        let logind = bus.builder().serve_at("/org/freedesktop/login1", manager).unwrap();
        let logind = logind.serve_at(SESSION, Session(hints_tx)).unwrap().name("org.freedesktop.login1").unwrap();
        let (logind, connection) = (logind.build().await.unwrap(), bus.connection().await);
        let (lock_tx, lock_requests) = unbounded_channel();
        let bridge = SessionBridge::new(connection.clone(), lock_tx);
        Stalled { bus, logind, connection, bridge, asked, answer, hints, lock_requests }
    }

    async fn emit_lock(from: &zbus::Connection, to: Option<&str>, session: &str) {
        from.emit_signal(to, session, "org.freedesktop.login1.Session", "Lock", &()).await.unwrap();
    }

    #[test]
    fn signals_kept_for_later_are_locks_and_unlocks_once_each_up_to_a_bound() {
        let signal = |session: usize, member: &str| {
            let path = format!("/org/freedesktop/login1/session/_{session}");
            zbus::Message::signal(path, "org.freedesktop.login1.Session", member).unwrap().build(&()).unwrap()
        };
        let mut heard = Vec::new();
        for member in ["Lock", "Lock", "Unlock", "PauseDevice"] {
            keep(&mut heard, signal(0, member));
        }
        let members: Vec<_> = heard.iter().map(|kept| kept.header().member().unwrap().to_string()).collect();
        assert_eq!(members, ["Lock", "Unlock"]);
        for session in 1..=MAX_HEARD {
            keep(&mut heard, signal(session, "Lock"));
        }
        assert_eq!(heard.len(), MAX_HEARD);
    }

    /// More signals than zbus queues for a stream leave the connection working while logind stalls.
    /// Once it answers, this session's lock comes through, without another session's or a forged one.
    #[tokio::test]
    async fn a_lock_and_the_last_hint_from_before_logind_answers_are_kept() {
        let mut logind = stalled(0).await;
        within(logind.asked.recv()).await;
        logind.bridge.publish_locked_hint(false);
        logind.bridge.publish_locked_hint(true);
        let stranger = logind.bus.connection().await;
        let us = logind.connection.unique_name().unwrap().as_str();
        emit_lock(&stranger, Some(us), SESSION).await;
        for _ in 0..100 {
            emit_lock(&logind.logind, None, "/org/freedesktop/login1/session/other").await;
        }
        emit_lock(&logind.logind, None, SESSION).await;
        // The bus has routed every signal once it answers their sender, so ours is behind them.
        for connection in [&logind.logind, &logind.connection] {
            let dbus = zbus::fdo::DBusProxy::new(connection).await.unwrap();
            within(dbus.get_id()).await.expect("the connection still answers");
        }
        logind.answer.notify_one();
        assert_eq!(within(logind.hints.recv()).await, Some(true));
        assert_eq!(within(logind.lock_requests.recv()).await, Some(()));
        let another = tokio::time::timeout(std::time::Duration::from_millis(100), logind.lock_requests.recv());
        assert!(another.await.is_err(), "only logind's lock for this session counts");
    }

    #[tokio::test]
    async fn a_logind_that_fails_first_still_gets_hints_and_locks_the_screen_later() {
        // The whole first try: `XDG_SESSION_ID`, when set, then `auto`.
        let named = std::env::var_os("XDG_SESSION_ID").is_some_and(|id| !id.is_empty());
        let mut logind = stalled(1 + u32::from(named)).await;
        logind.answer.notify_one();
        for locked in [true, false] {
            logind.bridge.publish_locked_hint(locked);
            assert_eq!(within(logind.hints.recv()).await, Some(locked));
        }
        emit_lock(&logind.logind, None, SESSION).await;
        assert_eq!(within(logind.lock_requests.recv()).await, Some(()));
    }
}
