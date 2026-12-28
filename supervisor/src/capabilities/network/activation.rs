//! One NetworkManager activation, a join's or a profile's, watched to its verdict, and the
//! activations `ActiveConnections` lists.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};
use shared::warn;
use tokio::sync::mpsc::UnboundedSender;
use zbus::names::OwnedUniqueName;
use zbus::zvariant::OwnedObjectPath;

use super::devices::forward_nm_signal;
use super::intent::connect_error_text;
use super::proxies::{
    ACTIVE_STATE_ACTIVATED, ACTIVE_STATE_DEACTIVATED, ActiveConnectionProxy, REASON_NEW_ACTIVATION, REASON_NO_SECRETS,
    StateChangedStream,
};
use super::{NetworkController, NetworkSignal};
use crate::capabilities::{bind_uncached, get_property};

/// Backstop for an activation that stops answering without a verdict.
/// ponytail: 90 s for Wi-Fi joins and VPNs alike, past NetworkManager's own defaults (45 s DHCP
/// after association, 60 s `vpn.timeout`); a profile with longer timeouts set is cut off at 90 s.
/// Upgrade path: read the profile's `ipv4.dhcp-timeout` or `vpn.timeout`.
pub(super) const ACTIVATION_CEILING: std::time::Duration = std::time::Duration::from_secs(90);

/// The failure reasons in `changes` that one of `devices` sent.
pub(super) fn reasons_on(
    changes: BoxStream<'static, zbus::Message>,
    devices: Vec<OwnedObjectPath>,
) -> BoxStream<'static, u32> {
    let on_device = move |message: &zbus::Message| devices.iter().any(|device| message.header().path() == Some(device));
    changes
        .filter_map(move |message| {
            let body = Some(message)
                .filter(&on_device)
                .and_then(|message| message.body().deserialize::<(u32, u32, u32)>().ok());
            std::future::ready(body.map(|(_, _, reason)| reason))
        })
        .boxed()
}

/// An activation's verdict: the error text, and whether NM rejected the key. `outcome` is `None`
/// when the Supervisor's own ceiling ran out, else `activation_outcome`'s result.
pub(super) fn activation_verdict(outcome: Option<Result<(), Option<u32>>>) -> (Option<String>, bool) {
    match outcome {
        None => (Some("connection timed out".to_string()), false),
        // Another activation took the device: replaced, not failed.
        Some(Ok(()) | Err(Some(REASON_NEW_ACTIVATION))) => (None, false),
        Some(Err(reason)) => (
            Some(reason.map_or("connection failed", connect_error_text).to_string()),
            reason == Some(REASON_NO_SECRETS),
        ),
    }
}

/// Every active connection's StateChanged, which `ActiveConnections` does not report. Each also
/// sets `activity`, so the next rebuild re-reads which profiles are active.
pub(super) async fn forward_active_changes(
    connection: &zbus::Connection,
    nm_owner: Arc<Mutex<Option<OwnedUniqueName>>>,
    events: UnboundedSender<NetworkSignal>,
    activity: Arc<AtomicBool>,
) {
    let rule = "type='signal',sender='org.freedesktop.NetworkManager',interface='org.freedesktop.NetworkManager.Connection.Active',member='StateChanged'";
    forward_nm_signal(connection, nm_owner, rule, events, move |_| {
        activity.store(true, Ordering::Relaxed);
        Some(NetworkSignal::Changed)
    })
    .await;
}

impl NetworkController {
    /// Every device's `StateChanged` from NetworkManager, subscribed before an activation so a
    /// failure ahead of its watch keeps its reason; [`reasons_on`] narrows it to the activation's device.
    pub(super) async fn device_changes(&self) -> zbus::Result<BoxStream<'static, zbus::Message>> {
        let mut rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.NetworkManager.Device")?
            .member("StateChanged")?;
        // zbus takes a well-known `sender` for any sender, so a signal another client sends to the
        // Supervisor directly would queue below; NetworkManager's unique name drops it first. Without
        // one NetworkManager is gone, and with it any verdict. Off-bus, no one else sends.
        if self.connection.unique_name().is_some() {
            let owner = self.nm_owner.lock().expect("mutex poisoned").clone();
            let owner = owner.ok_or_else(|| zbus::Error::Failure("NetworkManager is not running".into()))?;
            rule = rule.sender(owner.into_inner())?;
        }
        // Unread while the activation's calls run, and a full queue stalls the connection's reader,
        // their replies included. ponytail: past 1024 of NetworkManager's device state changes during
        // one activation's calls; it sends about ten a device. Upgrade path: buffer the stream while
        // the calls run, in the task that reads it, so a failure queued ahead of `State` stays ahead.
        let changes = zbus::MessageStream::for_match_rule(rule.build(), &self.connection, Some(1024)).await?;
        Ok(changes.filter_map(|message| std::future::ready(message.ok())).boxed())
    }

    /// Returns the device's failure reason from `reasons`; the active connection reports only
    /// disconnection. NM emits the device signal first, so `biased` reads it before the verdict.
    pub(super) async fn activation_outcome(
        &self,
        active: &OwnedObjectPath,
        mut reasons: BoxStream<'static, u32>,
    ) -> Result<(), Option<u32>> {
        // Use the signals, not `receive_state_changed()`: the property stream gives no reason.
        let (mut changes, settled) = self.watch_active(active).await.map_err(|err| {
            warn!("failed to watch the activation {active}: {err}");
            None
        })?;
        let mut reason = None;
        // NM follows FAILED with DISCONNECTED(NONE); keep the failure reason.
        let keep = |reason: Option<u32>, next: u32| if next == 0 { reason } else { Some(next) };
        if let Some(activated) = settled {
            // A failure before the watch queued its device signal ahead of the `State` reply.
            while let Some(Some(next)) = reasons.next().now_or_never() {
                reason = keep(reason, next);
            }
            return activated.then_some(()).ok_or(reason);
        }
        loop {
            tokio::select! {
                biased;
                Some(next) = reasons.next() => reason = keep(reason, next),
                change = changes.next() => {
                    // `None`: the object disappeared without a terminal state.
                    let Some(change) = change else { return Err(reason) };
                    let Ok(args) = change.args() else { continue };
                    match args.state {
                        ACTIVE_STATE_ACTIVATED => return Ok(()),
                        ACTIVE_STATE_DEACTIVATED => return Err(reason),
                        _ => {}
                    }
                }
            }
        }
    }

    /// `active`'s StateChanged stream and, if State already reads settled, whether it activated.
    /// Subscribing first lets the read cover a verdict that came before it.
    pub(super) async fn watch_active(
        &self,
        active: &OwnedObjectPath,
    ) -> zbus::Result<(StateChangedStream, Option<bool>)> {
        let proxy = bind_uncached::<ActiveConnectionProxy>(&self.connection, active.clone()).await?;
        let changes = proxy.receive_active_state_changed().await?;
        let settled = match proxy.state().await {
            Ok(ACTIVE_STATE_ACTIVATED) => Some(true),
            // NetworkManager unexports an activation once it ends, which a fast failure does first;
            // GDBus names that error UnknownMethod (GLib 2.90), not UnknownObject.
            Ok(ACTIVE_STATE_DEACTIVATED) | Err(_) => Some(false),
            Ok(_) => None,
        };
        Ok((changes, settled))
    }

    /// Active connections as `(path, uuid, state)`, read uncached: `nm`'s cache outlives a restarted
    /// NetworkManager, and a cached proxy per rebuild costs a `GetAll` and a match rule.
    pub(super) async fn active_connections(&self) -> zbus::Result<Vec<(OwnedObjectPath, String, u32)>> {
        let mut active = Vec::new();
        let paths = get_property::<Vec<OwnedObjectPath>>(self.nm.inner(), "ActiveConnections").await?;
        for path in paths.unwrap_or_default() {
            let Ok(proxy) = bind_uncached::<ActiveConnectionProxy>(&self.connection, path.clone()).await else {
                continue;
            };
            if let (Ok(uuid), Ok(state)) = tokio::join!(proxy.uuid(), proxy.state()) {
                active.push((path, uuid, state));
            }
        }
        Ok(active)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::capabilities::network::connect::tests::attempting;
    use crate::capabilities::test_support::within;

    const ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/3";
    const DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/4";

    /// A device's `StateChanged` that another client sends straight to the Supervisor is not NM's.
    #[tokio::test]
    async fn only_networkmanager_reports_a_device_failure() {
        let bus = crate::capabilities::test_support::private_bus().await;
        let nm = bus.builder().name("org.freedesktop.NetworkManager").unwrap().build().await.unwrap();
        let (ours, impostor) = (bus.connection().await, bus.connection().await);
        let (mut controller, _events, _peer) = attempting(Ok).await;
        controller.connection = ours.clone();
        assert!(controller.device_changes().await.is_err(), "no NetworkManager, no verdict to watch");
        *controller.nm_owner.lock().unwrap() = nm.unique_name().cloned();
        let changes = controller.device_changes().await.unwrap();
        let mut reasons = reasons_on(changes, vec![OwnedObjectPath::try_from(DEVICE).unwrap()]);
        let (device, direct) = ("org.freedesktop.NetworkManager.Device", ours.unique_name().unwrap().to_string());
        impostor
            .emit_signal(Some(direct.as_str()), DEVICE, device, "StateChanged", &(120u32, 50u32, 7u32))
            .await
            .unwrap();
        // Answered only once the bus has routed the impostor's signal, so it reaches `ours` first.
        zbus::fdo::DBusProxy::new(&impostor).await.unwrap().get_id().await.unwrap();
        nm.emit_signal(None::<&str>, DEVICE, device, "StateChanged", &(120u32, 50u32, 9u32)).await.unwrap();
        assert_eq!(within(reasons.next()).await, Some(9));
    }

    #[tokio::test]
    async fn an_impostor_flood_delays_neither_a_genuine_signal_nor_a_method_call() {
        let bus = crate::capabilities::test_support::private_bus().await;
        let nm = bus.builder().name("org.freedesktop.NetworkManager").unwrap().build().await.unwrap();
        let (ours, impostor) = (bus.connection().await, bus.connection().await);
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let owner = Some(nm.unique_name().unwrap().to_owned());
        forward_active_changes(&ours, Arc::new(Mutex::new(owner)), events, Arc::default()).await;
        let interface = "org.freedesktop.NetworkManager.Connection.Active";

        let direct = ours.unique_name().unwrap().to_string();
        for _ in 0..200 {
            impostor
                .emit_signal(Some(direct.as_str()), ACTIVE, interface, "StateChanged", &(2u32, 0u32))
                .await
                .unwrap();
        }
        zbus::fdo::DBusProxy::new(&impostor).await.unwrap().get_id().await.unwrap();
        let bound = Duration::from_secs(2);
        let call = async { zbus::fdo::DBusProxy::new(&ours).await.unwrap().get_id().await.unwrap() };
        tokio::time::timeout(bound, call).await.expect("an unrelated call on the flooded connection must answer");
        nm.emit_signal(None::<&str>, ACTIVE, interface, "StateChanged", &(2u32, 0u32)).await.unwrap();

        let genuine = tokio::time::timeout(bound, received.recv()).await;
        assert_eq!(
            genuine.expect("NetworkManager's signal must not queue behind the flood"),
            Some(NetworkSignal::Changed)
        );
        let more = tokio::time::timeout(Duration::from_millis(50), received.recv()).await;
        assert!(more.is_err(), "the impostors' StateChanged must not rebuild the state");
    }
}
