//! Session-bus inhibit hosting for `mantle.idle`: `org.freedesktop.ScreenSaver` (ADR-0231) and
//! `org.freedesktop.PowerManagement` (ADR-0414).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shared::{debug, warn};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;

use super::controller::{IdleController, open_shared_fd};
use super::inhibit::{InhibitState, LiveInhibit, apply_inhibit, apply_release_inhibit};
use super::state::IdleInhibitor;
use crate::task::AbortOnDrop;

/// Every D-Bus inhibit client at once, as one entry in [`InhibitState::counts`]. Generation ids
/// are handed out from 1 upwards, so the top of the range can never be one, and
/// [`super::inhibit::cleanup_generation_inhibit`] can never drop a browser's hold on a config reload.
const BUS_HOLDER: u32 = u32::MAX;

/// ponytail: holds past these are refused with a D-Bus error. Per peer, so a client leaking a hold
/// per play reaches its own limit first. Every sandboxed app shares the portal's peer, so one leaky
/// app's 16 holds make the others' `Inhibit` fail. Upgrade: count per app through the portal's
/// `app_id`.
const MAX_BUS_HOLDS_PER_PEER: usize = 16;
pub(super) const MAX_BUS_HOLDS: usize = 64;

/// Session-bus `Inhibit`: records and counts the hold, its text capped. `None` past either limit.
fn apply_bus_inhibit(state: &mut InhibitState, service: &str, peer: String, hold: IdleInhibitor) -> Option<u32> {
    let hold = super::state::inhibitor(&hold.who, &hold.why);
    let held = state.holds.values().filter(|(holder, _)| *holder == peer).count();
    if held >= MAX_BUS_HOLDS_PER_PEER || state.holds.len() >= MAX_BUS_HOLDS {
        // Warned once per peer: a refused video that then blanks the screen should leave a trace,
        // and a client retrying in a loop should not flood.
        shared::warn_first!(
            format!("{service} limit {peer}"),
            "refused a {service} hold from {peer} ({:?}): it holds {held}, {} in all",
            hold.who,
            state.holds.len()
        );
        return None;
    }
    let cookie = state.next_cookie;
    // Never hand out 0: it is a legal cookie that clients routinely read as failure.
    state.next_cookie = cookie.wrapping_add(1).max(1);
    state.holds.insert(cookie, (peer, hold));
    apply_inhibit(&mut state.counts, BUS_HOLDER);
    Some(cookie)
}

/// Session-bus `UnInhibit`. `None` for a cookie nothing holds, which must not move the refcount:
/// a client releasing twice would otherwise drop someone else's hold. Only `owner` releases its
/// own cookie: cookies are small integers any session client could guess.
fn apply_bus_release(state: &mut InhibitState, cookie: u32, owner: &str) -> Option<bool> {
    if state.holds.get(&cookie)?.0 != owner {
        return None;
    }
    state.holds.remove(&cookie);
    Some(apply_release_inhibit(&mut state.counts, BUS_HOLDER))
}

/// Every cookie a departed peer held (ADR-0231). A client that crashes mid-video sends no
/// `UnInhibit`, so without this the session never idles or suspends again.
fn drop_bus_peer(state: &mut InhibitState, departed: &str) -> Option<bool> {
    let cookies: Vec<u32> =
        state.holds.iter().filter(|(_, (peer, _))| peer == departed).map(|(cookie, _)| *cookie).collect();
    // Fold rather than return each: only the last release can reach zero, and the caller closes
    // the fd once.
    cookies.into_iter().filter_map(|cookie| apply_bus_release(state, cookie, departed)).last()
}

/// KDE's screen locker registered both object paths, and clients have expected one or the other
/// ever since; niri and noctalia both answer on both (ADR-0231).
const SCREENSAVER_BUS_NAME: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_OBJECT_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
const POWER_MANAGEMENT_BUS_NAME: &str = "org.freedesktop.PowerManagement";
const POWER_MANAGEMENT_OBJECT_PATH: &str = "/org/freedesktop/PowerManagement/Inhibit";

fn sender_peer(header: &Header<'_>, method: &str) -> zbus::fdo::Result<String> {
    header.sender().map(ToString::to_string).ok_or_else(|| zbus::fdo::Error::Failed(format!("{method} without sender")))
}

/// Exported `org.freedesktop.ScreenSaver` (ADR-0231), registered on both KDE object paths.
struct ScreenSaver {
    controller: IdleController,
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    /// `application_name` is empty whenever the caller is xdg-desktop-portal on an application's
    /// behalf, which is how Firefox and Chromium arrive, so `reason` is usually the only label.
    async fn inhibit(
        &self,
        application_name: String,
        reason: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<u32> {
        let peer = sender_peer(&header, "Inhibit")?;
        self.controller
            .bus_inhibit(BusInhibit::ScreenSaver, peer, application_name, reason, Some(connection), None)
            .await
    }

    async fn un_inhibit(&self, cookie: u32, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let peer = sender_peer(&header, "UnInhibit")?;
        self.controller.bus_release(BusInhibit::ScreenSaver, cookie, &peer, None).await
    }
}

/// Exported `org.freedesktop.PowerManagement.Inhibit` for sleep holds.
struct PowerManagementInhibit {
    controller: IdleController,
}

#[zbus::interface(name = "org.freedesktop.PowerManagement.Inhibit")]
impl PowerManagementInhibit {
    async fn inhibit(
        &self,
        application: String,
        reason: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<u32> {
        let peer = sender_peer(&header, "Inhibit")?;
        let connection = emitter.connection();
        self.controller
            .bus_inhibit(BusInhibit::PowerManagement, peer, application, reason, Some(connection), Some(&emitter))
            .await
    }

    async fn un_inhibit(
        &self,
        cookie: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let peer = sender_peer(&header, "UnInhibit")?;
        self.controller.bus_release(BusInhibit::PowerManagement, cookie, &peer, Some(&emitter)).await
    }

    async fn has_inhibit(&self) -> bool {
        !self.controller.sleep_inhibit.state.lock().await.holds.is_empty()
    }

    #[zbus(signal)]
    pub(crate) async fn has_inhibit_changed(emitter: &SignalEmitter<'_>, has_inhibit: bool) -> zbus::Result<()>;
}

/// Which inbound session-bus inhibit service is acting.
#[derive(Clone, Copy)]
pub(crate) enum BusInhibit {
    ScreenSaver,
    PowerManagement,
}

/// Owns the session-bus connection and departure-watcher task while `org.freedesktop.ScreenSaver`
/// or `org.freedesktop.PowerManagement` is claimed. Dropping the last owner aborts the watcher
/// (whose `NameOwnerChangedStream` holds a strong connection handle) and drops the connection,
/// releasing the bus name(s) cleanly.
pub(super) struct BusLease {
    _watcher: Option<AbortOnDrop>,
    _connection: zbus::Connection,
}

impl IdleController {
    fn bus_target(&self, kind: BusInhibit) -> (&LiveInhibit, &'static str) {
        match kind {
            BusInhibit::ScreenSaver => (&self.inhibit, "ScreenSaver"),
            BusInhibit::PowerManagement => (&self.sleep_inhibit, "PowerManagement"),
        }
    }

    /// Session-bus `Inhibit`: `ScreenSaver` takes the shared `idle` fd (ADR-0231);
    /// `PowerManagement` takes a shared `sleep` fd, which never closes the idle gate (ADR-0412).
    pub(crate) async fn bus_inhibit(
        &self,
        kind: BusInhibit,
        peer: String,
        who: String,
        why: String,
        connection: Option<&zbus::Connection>,
        emitter: Option<&SignalEmitter<'_>>,
    ) -> zbus::fdo::Result<u32> {
        let (target, name) = self.bus_target(kind);
        let (cookie, live) = {
            let mut state = target.state.lock().await;
            // Verify the sender still owns its unique name under the lock shared with
            // `watch_bus_peers`, so a client that exits before this handler runs cannot leak an fd.
            if let Some(connection) = connection
                && !peer_alive(connection, &peer).await.unwrap_or(true)
            {
                return Err(zbus::fdo::Error::Failed("sender already left the bus".into()));
            }
            let was_empty = state.holds.is_empty();
            let cookie = apply_bus_inhibit(&mut state, name, peer.clone(), super::state::IdleInhibitor { who, why })
                .ok_or_else(|| zbus::fdo::Error::LimitsExceeded(format!("too many {name} holds")))?;
            // As recorded, so logind gets the capped reason too.
            let reason = state.holds[&cookie].1.why.clone();
            open_shared_fd(target, &mut state, BUS_HOLDER, &reason).await;
            if matches!(kind, BusInhibit::PowerManagement) && state.fd.is_none() {
                apply_bus_release(&mut state, cookie, &peer);
                return Err(zbus::fdo::Error::Failed("logind refused sleep inhibit".into()));
            }
            if was_empty && let Some(emitter) = emitter {
                let _ = PowerManagementInhibit::has_inhibit_changed(emitter, true).await;
            }
            // Publish under `state` so concurrent inhibit/release/departure pushes stay ordered.
            let holds = bus_holds(&state);
            let live = holds.len();
            self.publish_bus_holds(kind, holds);
            (cookie, live)
        };
        // Debug, not info: a browser retakes its hold on every play, and the gate already says
        // once, at info, that something holds the session awake.
        debug!("{name}.Inhibit -> cookie {cookie}; {live} hold(s) now live");
        Ok(cookie)
    }

    /// Session-bus `UnInhibit`; refused for a cookie nothing holds or held by another `peer`.
    pub(crate) async fn bus_release(
        &self,
        kind: BusInhibit,
        cookie: u32,
        peer: &str,
        emitter: Option<&SignalEmitter<'_>>,
    ) -> zbus::fdo::Result<()> {
        let Some(live) = self.drop_bus_holds(kind, emitter, |s| apply_bus_release(s, cookie, peer)).await else {
            return Err(zbus::fdo::Error::Failed(format!("no inhibitor holds cookie {cookie}")));
        };
        debug!("{}.UnInhibit(cookie {cookie}); {live} hold(s) still live", self.bus_target(kind).1);
        Ok(())
    }

    async fn drop_bus_holds(
        &self,
        kind: BusInhibit,
        emitter: Option<&SignalEmitter<'_>>,
        drop_fn: impl FnOnce(&mut InhibitState) -> Option<bool>,
    ) -> Option<usize> {
        let (target, _) = self.bus_target(kind);
        let mut state = target.state.lock().await;
        if drop_fn(&mut state)? {
            state.fd = None;
        }
        if state.holds.is_empty()
            && let Some(emitter) = emitter
        {
            let _ = PowerManagementInhibit::has_inhibit_changed(emitter, false).await;
        }
        let holds = bus_holds(&state);
        let live = holds.len();
        self.publish_bus_holds(kind, holds);
        Some(live)
    }

    async fn release_departed_peer(&self, kind: BusInhibit, emitter: Option<&SignalEmitter<'_>>, departed: &str) {
        if self.drop_bus_holds(kind, emitter, |s| drop_bus_peer(s, departed)).await.is_some() {
            debug!("{departed} left the bus holding a {} inhibitor; released it", self.bus_target(kind).1);
        }
    }

    /// Held across the send; see the matching comment in `spawn_idle_event_forwarder`.
    fn publish_bus_holds(&self, kind: BusInhibit, holds: Vec<super::state::IdleInhibitor>) {
        let mut published = self.published.lock().expect("mutex poisoned");
        if let Some(next) = published.set_bus_holds(kind, holds) {
            let _ = self.state_tx.send(next);
        }
    }

    /// Clone without the session-bus lease, for objects and tasks owned by the lease itself so
    /// neither can form an `Arc` cycle back to the bus connection.
    fn without_lease(&self) -> Self {
        let mut clone = self.clone();
        clone.bus_lease = None;
        clone
    }

    /// Claims `org.freedesktop.ScreenSaver` (ADR-0231) and `org.freedesktop.PowerManagement` on
    /// `session_bus`, retaining the connection and one departure-watcher handle while either name
    /// is owned. Subscribes to departures first so no client can take a hold and leave unseen
    /// while `add_match` is still in flight.
    pub(super) async fn export_session_services(&mut self, session_bus: zbus::Connection) {
        let lost = "a crashed inhibit client's hold would outlive it";
        let departures = match zbus::fdo::DBusProxy::new(&session_bus).await {
            Ok(proxy) => crate::capabilities::name_departures(&proxy, lost).await,
            Err(err) => {
                warn!("cannot watch for departing inhibit clients: {err}; {lost}");
                None
            }
        };
        let controller = self.without_lease();
        // Start draining `departures` before claiming names so a burst of bus exits cannot fill
        // zbus's 64-message socket-reader queue while `claim_service` awaits `RequestName`.
        let watcher = departures.map(|names| {
            let watch = watch_bus_peers(names, controller.clone(), session_bus.clone());
            AbortOnDrop(crate::task::spawn(watch))
        });
        let lease = BusLease { _watcher: watcher, _connection: session_bus.clone() };
        let has_screensaver = claim_service(&session_bus, SCREENSAVER_BUS_NAME, &SCREENSAVER_OBJECT_PATHS, || {
            ScreenSaver { controller: controller.clone() }
        })
        .await;
        let has_power_management =
            claim_service(&session_bus, POWER_MANAGEMENT_BUS_NAME, &[POWER_MANAGEMENT_OBJECT_PATH], || {
                PowerManagementInhibit { controller: controller.clone() }
            })
            .await;
        if has_screensaver || has_power_management {
            self.bus_lease = Some(Arc::new(lease));
        }
    }
}

/// Checks whether `peer` still owns its unique name on `connection`. `Err` means the lookup
/// itself failed: `bus_inhibit` counts that as alive (refusing would push Gecko off `ScreenSaver`
/// to a sleep-only hold for the rest of its process, ADR-0414), while overflow reconciliation
/// keeps the hold and re-arms reconciliation so the next departure retries it.
async fn peer_alive(connection: &zbus::Connection, peer: &str) -> zbus::fdo::Result<bool> {
    let Ok(name) = zbus::names::BusName::try_from(peer) else { return Ok(false) };
    zbus::fdo::DBusProxy::new(connection).await?.name_has_owner(name).await
}

/// Exports `paths` before claiming `name` so any call routed to the new owner finds the object.
/// `DoNotQueue` lets an existing daemon keep the name rather than taking it mid-session for holds
/// this shell never saw; removes exports on failure so a shared connection serves no unowned object.
async fn claim_service<I: zbus::object_server::Interface>(
    session_bus: &zbus::Connection,
    name: &str,
    paths: &[&str],
    make: impl Fn() -> I,
) -> bool {
    for &path in paths {
        if let Err(err) = session_bus.object_server().at(path, make()).await {
            warn!("failed to export {name} at {path}: {err}");
        }
    }
    match session_bus.request_name_with_flags(name, zbus::fdo::RequestNameFlags::DoNotQueue.into()).await {
        // A fresh connection with `DoNotQueue` gets only `PrimaryOwner`; zbus turns `Exists` into `NameTaken`.
        Ok(_) => {
            debug!("holding {name}");
            true
        }
        Err(err) => {
            for &path in paths {
                let _ = session_bus.object_server().remove::<I, _>(path).await;
            }
            match err {
                zbus::Error::NameTaken => warn!("{name} is taken; another daemon answers its clients"),
                err => warn!("RequestName({name}) failed: {err}; no client's inhibit reaches this shell"),
            }
            false
        }
    }
}

fn bus_holds(state: &InhibitState) -> Vec<super::state::IdleInhibitor> {
    state.holds.values().map(|(_, hold)| hold.clone()).collect()
}

/// Bound on queued peer departures while a hold mutex is busy; past it, live holders are
/// reconciled with `NameHasOwner` instead of growing the queue.
const DEPARTURE_QUEUE_CAP: usize = 256;

/// Releases departed clients' holds across both services (ADR-0231). Drains the D-Bus stream
/// continuously into a bounded queue so waiting on a hold mutex never backpressures zbus's
/// 64-message socket reader and stalls `NameHasOwner` replies on the same connection; on
/// overflow, reconciles every live holder with `NameHasOwner`.
async fn watch_bus_peers(
    mut names: zbus::fdo::NameOwnerChangedStream,
    controller: IdleController,
    connection: zbus::Connection,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(DEPARTURE_QUEUE_CAP);
    let overflowed = AtomicBool::new(false);
    let drain = async {
        while let Some(signal) = futures_util::StreamExt::next(&mut names).await {
            if let Ok(args) = signal.args() {
                match tx.try_send(args.name.to_string()) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => overflowed.store(true, Ordering::Release),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        }
        drop(tx);
    };
    let apply = async {
        let pm_emitter = SignalEmitter::new(&connection, POWER_MANAGEMENT_OBJECT_PATH).ok();
        let services = [(BusInhibit::ScreenSaver, None), (BusInhibit::PowerManagement, pm_emitter.as_ref())];
        while let Some(departed) = rx.recv().await {
            if overflowed.swap(false, Ordering::AcqRel) {
                while rx.try_recv().is_ok() {}
                warn!("departure queue overflowed ({DEPARTURE_QUEUE_CAP}); reconciling live inhibit holders");
                for (kind, emitter) in services {
                    let peers: BTreeSet<String> = controller
                        .bus_target(kind)
                        .0
                        .state
                        .lock()
                        .await
                        .holds
                        .values()
                        .map(|(peer, _)| peer.clone())
                        .collect();
                    for peer in peers {
                        match peer_alive(&connection, &peer).await {
                            Ok(false) => controller.release_departed_peer(kind, emitter, &peer).await,
                            Ok(true) => {}
                            Err(err) => {
                                warn!("NameHasOwner({peer}) failed during reconcile: {err}; will retry");
                                overflowed.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            } else {
                for (kind, emitter) in services {
                    controller.release_departed_peer(kind, emitter, &departed).await;
                }
            }
        }
    };
    tokio::join!(drain, apply);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc::unbounded_channel;

    use super::super::controller::tests::{controller, released, taken};
    use super::super::inhibit::cleanup_generation_inhibit;
    use super::super::state::IdleState;
    use super::BusInhibit::*;
    use super::*;
    use crate::capabilities::logind::tests::REFUSED;
    use crate::capabilities::test_support::{private_bus, within};

    /// What the portal sends: no application name, a reason worth drawing.
    fn hold(why: &str) -> IdleInhibitor {
        IdleInhibitor { who: String::new(), why: why.to_string() }
    }

    /// Refused past either limit; a refusal moves no refcount, and a release makes room again.
    #[test]
    fn a_bus_hold_past_the_per_peer_or_total_limit_is_refused() {
        let mut state = InhibitState::default();
        for _ in 0..MAX_BUS_HOLDS_PER_PEER {
            apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing video")).unwrap();
        }
        assert_eq!(apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing video")), None);
        assert_eq!(state.counts[&BUS_HOLDER] as usize, MAX_BUS_HOLDS_PER_PEER);

        for peer in 0.. {
            if apply_bus_inhibit(&mut state, "ScreenSaver", format!(":2.{peer}"), hold("Playing")).is_none() {
                break;
            }
        }
        assert_eq!(state.holds.len(), MAX_BUS_HOLDS);
        let oldest = *state.holds.keys().next().unwrap();
        apply_bus_release(&mut state, oldest, ":1.42").unwrap();
        assert!(apply_bus_inhibit(&mut state, "ScreenSaver", ":3.0".into(), hold("Playing")).is_some());
    }

    /// Any session-bus application can call `Inhibit`, and every hold rides in the `mantle.idle` push.
    #[test]
    fn a_bus_holds_name_and_reason_are_capped_on_a_char_boundary() {
        let mut state = InhibitState::default();
        let long = format!("{}é{}", "a".repeat(255), "b".repeat(1024));

        let cookie = apply_bus_inhibit(
            &mut state,
            "ScreenSaver",
            ":1.42".into(),
            IdleInhibitor { who: long.clone(), why: long },
        )
        .unwrap();

        let (_, hold) = &state.holds[&cookie];
        assert_eq!(hold.who, "a".repeat(255), "the two-byte é straddles byte 256, so it goes whole");
        assert_eq!(hold.why, "a".repeat(255));
    }

    /// The whole point of one refcount: a browser's hold and a config's `idle:inhibit` are the
    /// same fd, so neither can drop it while the other wants it.
    #[test]
    fn a_bus_hold_never_closes_the_fd_a_config_generation_holds() {
        let mut state = InhibitState::default();
        apply_inhibit(&mut state.counts, 1);

        let cookie = apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing video")).unwrap();

        let transition = apply_bus_release(&mut state, cookie, ":1.42").expect("a live cookie");
        assert!(!transition, "generation 1 still holds it");
        assert!(apply_release_inhibit(&mut state.counts, 1), "and now the last holder is gone");
    }

    #[test]
    fn a_departed_peer_loses_its_own_holds_and_no_one_elses() {
        let mut state = InhibitState::default();
        apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing video")).unwrap();
        apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing audio")).unwrap();
        let survivor = apply_bus_inhibit(&mut state, "ScreenSaver", ":1.99".into(), hold("Presenting")).unwrap();

        let transition = drop_bus_peer(&mut state, ":1.42").expect("that peer held two");

        assert!(!transition, ":1.99 still holds one");
        assert_eq!(state.holds.keys().copied().collect::<Vec<u32>>(), vec![survivor]);
        assert!(drop_bus_peer(&mut state, ":1.99").expect("the last holder"));
        assert_eq!(drop_bus_peer(&mut state, ":1.42"), None, "a peer holding nothing releases nothing");
    }

    /// The reason [`BUS_HOLDER`] sits at the top of the range: a config reload reaps its own
    /// generation, and a film playing through it must not lose its hold.
    #[test]
    fn a_config_reload_reaps_its_generation_without_touching_a_bus_hold() {
        let mut state = InhibitState::default();
        apply_inhibit(&mut state.counts, 1);
        let cookie = apply_bus_inhibit(&mut state, "ScreenSaver", ":1.42".into(), hold("Playing video")).unwrap();

        let transition = cleanup_generation_inhibit(&mut state.counts, 1);

        assert!(!transition, "the browser still holds the session awake");
        assert_eq!(state.holds.len(), 1);
        assert!(apply_bus_release(&mut state, cookie, ":1.42").expect("a live cookie"));
    }

    async fn screensaver(client: &zbus::Connection) -> zbus::Proxy<'static> {
        zbus::Proxy::new(client, SCREENSAVER_BUS_NAME, SCREENSAVER_OBJECT_PATHS[0], SCREENSAVER_BUS_NAME)
            .await
            .expect("bind the exported ScreenSaver")
    }

    async fn pm_proxy(client: &zbus::Connection, dest: &str) -> zbus::Proxy<'static> {
        let dest = zbus::names::OwnedBusName::try_from(dest).unwrap();
        zbus::Proxy::new(client, dest, POWER_MANAGEMENT_OBJECT_PATH, "org.freedesktop.PowerManagement.Inhibit")
            .await
            .unwrap()
    }

    async fn next_bool(sig: &mut zbus::proxy::SignalStream<'_>) -> bool {
        within(futures_util::StreamExt::next(sig)).await.unwrap().body().deserialize().unwrap()
    }

    async fn wait_name_released(observer: &zbus::Connection, bus_name: &'static str) {
        let dbus = zbus::fdo::DBusProxy::new(observer).await.expect("bind org.freedesktop.DBus");
        let name = zbus::names::BusName::from_static_str(bus_name).expect("valid bus name");
        within(async {
            while dbus.name_has_owner(name.clone()).await.expect("NameHasOwner") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// The whole inbound path on a bus: a client's `UnInhibit`, a client that leaves holding one,
    /// and dropping the controller releases the bus name by aborting the live departure watcher.
    #[tokio::test]
    async fn a_screensaver_client_releasing_or_leaving_closes_the_logind_lock() {
        let (mut controller, mut locks, _logind) = controller().await;
        let bus = private_bus().await;
        controller.export_session_services(bus.connection().await).await;
        assert!(controller.bus_lease.is_some(), "the bus name was free");
        let observer = bus.connection().await;
        let client = screensaver(&observer).await;

        let cookie: u32 = client.call("Inhibit", &("", "Playing video")).await.expect("Inhibit");
        let lock = taken(&mut locks).await;
        client.call::<_, _, ()>("UnInhibit", &cookie).await.expect("UnInhibit of a live cookie");
        released(lock).await;
        client.call::<_, _, ()>("UnInhibit", &cookie).await.expect_err("nothing holds that cookie any more");

        let leaver = bus.connection().await;
        let _: u32 = screensaver(&leaver).await.call("Inhibit", &("", "Playing video")).await.expect("Inhibit");
        let lock = taken(&mut locks).await;
        leaver.close().await.expect("leave the bus");
        released(lock).await;

        drop(controller);
        wait_name_released(&observer, SCREENSAVER_BUS_NAME).await;
    }

    /// A ScreenSaver hold reaches the pushed state and the start snapshot, and leaves both on release.
    #[tokio::test]
    async fn a_screensaver_hold_is_published_and_snapshotted_until_released() {
        let (mut controller, mut locks, _logind) = controller().await;
        let (state_tx, mut pushed) = unbounded_channel();
        controller.state_tx = state_tx;
        let video = super::super::state::IdleInhibitor { who: "firefox".into(), why: "Playing video".into() };

        let cookie =
            controller.bus_inhibit(ScreenSaver, ":1.1".into(), video.who.clone(), video.why.clone(), None, None).await;
        let _lock = taken(&mut locks).await;
        let held = IdleState { inhibited: true, inhibitors: vec![video], ..IdleState::default() };
        assert_eq!(within(pushed.recv()).await, Some(held.clone()));
        assert_eq!(controller.snapshot(), held);

        controller.bus_release(ScreenSaver, cookie.expect("a cookie"), ":1.1", None).await.expect("a held cookie");
        assert_eq!(within(pushed.recv()).await, Some(IdleState::default()));
        assert_eq!(controller.snapshot(), IdleState::default());
    }

    /// PowerManagement.Inhibit: logind denial rolls back without signalling, sleep fd open/close,
    /// `HasInhibit`/`HasInhibitChanged` edges, peer departure (and late handler after exit),
    /// per-peer `LimitsExceeded`, and bus-name release on drop.
    #[tokio::test]
    async fn power_management_inhibit_holds_sleep_signals_changes_and_enforces_limits() {
        let (mut controller, mut locks, _logind) = controller().await;
        let bus = private_bus().await;
        controller.export_session_services(bus.connection().await).await;
        let observer = bus.connection().await;
        let client = pm_proxy(&observer, POWER_MANAGEMENT_BUS_NAME).await;
        let mut sig = client.receive_signal("HasInhibitChanged").await.unwrap();
        assert!(!client.call::<_, _, bool>("HasInhibit", &()).await.unwrap());
        client.call::<_, _, u32>("Inhibit", &("zen", REFUSED)).await.expect_err("logind denied");
        assert!(
            !client.call::<_, _, bool>("HasInhibit", &()).await.unwrap()
                && controller.snapshot() == IdleState::default()
        );

        let c1: u32 = client.call("Inhibit", &("zen", "Playing audio")).await.unwrap();
        let ((what, who, why, mode), lock) = within(locks.recv()).await.unwrap();
        assert_eq!((&*what, &*who, &*why, &*mode), ("sleep", "mantle", "Playing audio", "block"));
        assert!(next_bool(&mut sig).await && client.call::<_, _, bool>("HasInhibit", &()).await.unwrap());

        let c2: u32 = client.call("Inhibit", &("zen", "Video")).await.unwrap();
        client.call::<_, _, ()>("UnInhibit", &c1).await.unwrap();
        assert!(client.call::<_, _, bool>("HasInhibit", &()).await.unwrap());
        client.call::<_, _, ()>("UnInhibit", &c2).await.unwrap();
        released(lock).await;
        assert!(!next_bool(&mut sig).await && !client.call::<_, _, bool>("HasInhibit", &()).await.unwrap());
        client.call::<_, _, ()>("UnInhibit", &c2).await.expect_err("already released");

        let leaver = bus.connection().await;
        let departed = leaver.unique_name().unwrap().to_string();
        let _: u32 =
            pm_proxy(&leaver, POWER_MANAGEMENT_BUS_NAME).await.call("Inhibit", &("zen", "Audio")).await.unwrap();
        let lock = taken(&mut locks).await;
        assert!(next_bool(&mut sig).await);
        leaver.close().await.unwrap();
        released(lock).await;
        assert!(!next_bool(&mut sig).await);
        // A handler running after its sender already left must not leak an fd or hold.
        controller
            .bus_inhibit(PowerManagement, departed, "zen".into(), "Late".into(), Some(&observer), None)
            .await
            .expect_err("departed sender refused");
        assert!(locks.try_recv().is_err() && controller.snapshot() == IdleState::default());

        for _ in 0..MAX_BUS_HOLDS_PER_PEER {
            let _: u32 = client.call("Inhibit", &("zen", "hold")).await.unwrap();
        }
        let err = client.call::<_, _, u32>("Inhibit", &("zen", "over")).await.unwrap_err();
        assert!(matches!(err, zbus::Error::MethodError(n, _, _) if n == "org.freedesktop.DBus.Error.LimitsExceeded"));

        // Over 64 departures while `sleep_inhibit` is locked must not stall `ScreenSaver.Inhibit`
        // (and its `NameHasOwner` call) on the shared connection.
        let dbus = zbus::fdo::DBusProxy::new(&observer).await.unwrap();
        let mut observed = crate::capabilities::name_departures(&dbus, "burst").await.unwrap();
        let mut peers = Vec::with_capacity(70);
        for _ in 0..70 {
            peers.push(bus.connection().await);
        }
        let mut pending: BTreeSet<String> = peers.iter().map(|p| p.unique_name().unwrap().to_string()).collect();
        let hold_lock = controller.sleep_inhibit.state.lock().await;
        futures_util::future::join_all(peers.into_iter().map(|p| async { p.close().await.unwrap() })).await;
        within(async {
            while !pending.is_empty() {
                let sig = futures_util::StreamExt::next(&mut observed).await.unwrap();
                pending.remove(sig.args().unwrap().name.as_str());
            }
        })
        .await;
        let ss_cookie: u32 = within(screensaver(&observer).await.call("Inhibit", &("", "Burst"))).await.unwrap();
        drop(hold_lock);
        screensaver(&observer).await.call::<_, _, ()>("UnInhibit", &ss_cookie).await.unwrap();
        drop(controller);
        wait_name_released(&observer, POWER_MANAGEMENT_BUS_NAME).await;
    }

    /// Taken `org.freedesktop.PowerManagement` stays with its owner and removes its export even
    /// while `ScreenSaver` succeeds; `PowerManagement` alone keeps a lease when `ScreenSaver` is
    /// taken; when both are taken, no lease is kept.
    #[tokio::test]
    async fn power_management_name_taken_does_not_export() {
        let (mut first, _locks, _logind) = controller().await;
        let bus = private_bus().await;
        let rival = bus.builder().name(POWER_MANAGEMENT_BUS_NAME).unwrap().build().await.unwrap();
        let conn = bus.connection().await;
        let unique = conn.unique_name().unwrap().to_string();
        first.export_session_services(conn).await;
        assert!(first.bus_lease.is_some());
        let observer = bus.connection().await;
        let dbus = zbus::fdo::DBusProxy::new(&observer).await.unwrap();
        let owner = dbus.get_name_owner(POWER_MANAGEMENT_BUS_NAME.try_into().unwrap()).await.unwrap();
        assert_eq!(owner.as_str(), rival.unique_name().unwrap().as_str());
        let err = pm_proxy(&observer, &unique).await.call::<_, _, bool>("HasInhibit", &()).await.unwrap_err();
        assert!(matches!(err, zbus::Error::MethodError(n, _, _) if n == "org.freedesktop.DBus.Error.UnknownObject"));
        let (mut second, _, _logind2) = controller().await;
        second.export_session_services(bus.connection().await).await;
        assert!(second.bus_lease.is_none());
        drop(rival);
        wait_name_released(&observer, POWER_MANAGEMENT_BUS_NAME).await;
        second.export_session_services(bus.connection().await).await;
        assert!(second.bus_lease.is_some());
        assert!(
            !pm_proxy(&observer, POWER_MANAGEMENT_BUS_NAME).await.call::<_, _, bool>("HasInhibit", &()).await.unwrap()
        );
    }
}
