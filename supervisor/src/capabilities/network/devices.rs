//! NetworkManager devices for `mantle.network`: resolving the Wi-Fi and wired devices, and the
//! forwarder tasks that turn their signals, and the manager's, into [`NetworkSignal`]s.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{FutureExt, Stream, StreamExt, stream, stream_select};
use tokio::sync::mpsc::UnboundedSender;
use zbus::names::OwnedUniqueName;
use zbus::zvariant::OwnedObjectPath;

use super::proxies::{
    AccessPointProxy, DEVICE_TYPE_ETHERNET, DEVICE_TYPE_WIFI, DeviceProxy, NetworkManagerProxy, WiredProxy,
    WirelessProxy,
};
use super::{NetworkController, NetworkSignal};
use crate::capabilities::{bind, bind_uncached, forward_until_closed};
use crate::task::AbortOnDrop;
use shared::{debug, error, warn};

/// One resolved Wi-Fi device: its path for `AddAndActivateConnection2`, plus the `Device` and
/// `Device.Wireless` proxies. Association state and APs use those two interfaces on one object.
#[derive(Clone)]
pub(super) struct WifiDevice {
    pub(super) id: String,
    pub(super) device_path: OwnedObjectPath,
    pub(super) device: DeviceProxy<'static>,
    pub(super) wireless: WirelessProxy<'static>,
}

/// One resolved Ethernet device. Its path feeds `ActivateConnection`, its `Device` proxy feeds
/// `ethernet_enabled` and the address, and its `Device.Wired` proxy feeds the link speed.
#[derive(Clone)]
pub(super) struct EthernetDevice {
    pub(super) path: OwnedObjectPath,
    pub(super) device: DeviceProxy<'static>,
    pub(super) wired: WiredProxy<'static>,
}

/// The Wi-Fi and wired devices NetworkManager has now, with the tasks watching them. Replaced whole
/// on [`NetworkSignal::DevicesChanged`]; callers clone devices out, so no await holds the lock.
#[derive(Default)]
pub(super) struct Devices {
    pub(super) wifi: Vec<WifiDevice>,
    pub(super) ethernet: Vec<EthernetDevice>,
    /// Ended when the set is replaced, so a removed device's watchers stop with it.
    pub(super) _watchers: Vec<AbortOnDrop>,
}

/// Binds every Wi-Fi and wired device from `GetAllDevices`. Unreadable devices are logged and
/// skipped.
pub(super) async fn resolve_devices(
    connection: &zbus::Connection,
    nm: &NetworkManagerProxy<'static>,
) -> zbus::Result<(Vec<WifiDevice>, Vec<EthernetDevice>)> {
    let mut wifi = Vec::new();
    let mut ethernet = Vec::new();
    for path in nm.get_all_devices().await? {
        // Probe uncached: a cached proxy's first read triggers `GetAll`, match rules and
        // `GetNameOwner`, paid for every unrelated device on each `DevicesChanged`.
        let probe = match bind_uncached::<DeviceProxy>(connection, path.clone()).await {
            Ok(probe) => probe,
            Err(err) => {
                debug!("failed to bind device {path}: {err}");
                continue;
            }
        };
        let device_type = match probe.device_type().await {
            Ok(device_type) => device_type,
            Err(err) => {
                debug!("failed to read device_type for {path}: {err}");
                continue;
            }
        };
        match device_type {
            DEVICE_TYPE_ETHERNET => {
                match tokio::try_join!(
                    bind::<DeviceProxy>(connection, path.clone()),
                    bind::<WiredProxy>(connection, path.clone()),
                ) {
                    Ok((device, wired)) => ethernet.push(EthernetDevice { path, device, wired }),
                    Err(err) => debug!("failed to bind wired device {path}: {err}"),
                }
            }
            DEVICE_TYPE_WIFI => {
                let id = match probe.interface().await {
                    Ok(id) => id,
                    Err(err) => {
                        debug!("failed to read interface for {path}: {err}");
                        continue;
                    }
                };
                if id.is_empty() || wifi.iter().any(|other: &WifiDevice| other.id == id) {
                    warn!("skipping Wi-Fi device {path} with empty or duplicate interface {id:?}");
                    continue;
                }
                match tokio::try_join!(
                    bind::<DeviceProxy>(connection, path.clone()),
                    bind::<WirelessProxy>(connection, path.clone()),
                ) {
                    Ok((device, wireless)) => wifi.push(WifiDevice { id, device_path: path, device, wireless }),
                    Err(err) => debug!("failed to bind wireless device {path}: {err}"),
                }
            }
            _ => {}
        }
    }
    Ok((wifi, ethernet))
}

/// Starts the per-device watchers for one device set which end when dropped.
pub(super) fn watch_devices(
    connection: &zbus::Connection,
    wifi: &[WifiDevice],
    ethernet: &[EthernetDevice],
    events: &UnboundedSender<NetworkSignal>,
) -> Vec<AbortOnDrop> {
    let mut watchers = Vec::new();
    for wifi in wifi {
        let (id, wireless) = (wifi.id.clone(), wifi.wireless.clone());
        watchers.push(AbortOnDrop(spawn_wifi_forwarder(connection.clone(), id, wireless, events.clone())));
        watchers.push(AbortOnDrop(spawn_device_state_forwarder(wifi.device.clone(), events.clone())));
    }
    if wifi.is_empty() {
        debug!("no Wi-Fi device found; scan and access-point events wait for one to appear");
    }
    for device in ethernet {
        watchers.push(AbortOnDrop(spawn_device_state_forwarder(device.device.clone(), events.clone())));
    }
    watchers
}

/// Forwards `org.freedesktop.NetworkManager.Device.Wireless` events to `events` until the
/// connection drops. Spawned once by [`NetworkController::new`] so borrow-heavy streams stay out
/// of `main.rs`'s top-level `select!`; a dropped receiver ends it on the next send.
///
/// `ActiveAccessPoint` is the only watched property that moves when the radio joins or leaves.
/// Watching only the AP set and `LastScan` left `connected` frozen, so an association after bar
/// startup read offline until the next scan, minutes later.
///
/// It owns the associated AP's strength watch, retargeted and aborted with each association.
/// Otherwise an orphan would rebuild for an AP nothing is connected to (ADR-0082).
fn spawn_wifi_forwarder(
    connection: zbus::Connection,
    id: String,
    wireless: WirelessProxy<'static>,
    events: UnboundedSender<NetworkSignal>,
) -> tokio::task::JoinHandle<()> {
    crate::task::spawn(async move {
        let ap_set = tokio::try_join!(wireless.receive_access_point_added(), wireless.receive_access_point_removed());
        let mut ap_set_changed = match ap_set {
            Ok((added, removed)) => stream::select(added.map(drop), removed.map(drop)),
            Err(err) => {
                warn!("failed to subscribe to AccessPointAdded/AccessPointRemoved: {err}");
                return;
            }
        };
        let mut last_scan_changed = wireless.receive_last_scan_changed().await;
        let mut active_ap_changed = wireless.receive_active_access_point_changed().await;
        // The first `active_ap_changed` emission fills the property cache, so an existing
        // association is watched without a startup read. A `JoinSet` aborts its task when dropped,
        // so aborting this watcher on a device rescan stops the strength watch too.
        let mut strength = tokio::task::JoinSet::new();

        loop {
            tokio::select! {
                Some(()) = ap_set_changed.next() => {
                    if events.send(NetworkSignal::Changed).is_err() { break; }
                }
                Some(change) = active_ap_changed.next() => {
                    strength.shutdown().await;
                    if let Ok(path) = change.get().await {
                        strength.extend(strength_forwarder(&connection, path, events.clone()));
                    }
                    if events.send(NetworkSignal::Changed).is_err() { break; }
                }
                Some(_) = last_scan_changed.next() => {
                    if events.send(NetworkSignal::ScanCompleted(id.clone())).is_err() { break; }
                }
                else => break,
            }
        }
    })
}

/// Forwards the associated AP's `Strength` as [`NetworkSignal::Changed`], keeping bars current
/// between scans. `None` for NetworkManager's `/` path means no association.
///
/// Watch only the associated AP. On real hardware over 180s it emitted 26 times, a quiet 6-second
/// poll, versus 76 events across 17 APs, one every 2.4s indefinitely. The others are read after
/// each scan, which is when NetworkManager moves them; ADR-0029 item 6 required this measured
/// choice before adding debounce.
fn strength_forwarder(
    connection: &zbus::Connection,
    path: OwnedObjectPath,
    events: UnboundedSender<NetworkSignal>,
) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
    if path.as_str() == "/" {
        return None;
    }
    let connection = connection.clone();
    Some(async move {
        let access_point = match bind::<AccessPointProxy>(&connection, path.clone()).await {
            Ok(access_point) => access_point,
            Err(err) => {
                debug!("failed to bind the associated access point {path}: {err}");
                return;
            }
        };
        forward_throttled(access_point.receive_strength_changed().await, &events, STRENGTH_INTERVAL).await;
    })
}

/// Longest a burst of signal-strength changes holds off a rebuild; each one costs per-device D-Bus reads.
const STRENGTH_INTERVAL: Duration = Duration::from_secs(3);

/// Sends [`NetworkSignal::Changed`] for the first item, then at most once per `interval`, with a
/// trailing send when items arrived meanwhile, so the last value always lands.
async fn forward_throttled<T>(
    mut items: impl Stream<Item = T> + Unpin,
    events: &UnboundedSender<NetworkSignal>,
    interval: Duration,
) {
    while items.next().await.is_some() {
        loop {
            if events.send(NetworkSignal::Changed).is_err() {
                return;
            }
            tokio::time::sleep(interval).await;
            let mut more = false;
            while items.next().now_or_never().flatten().is_some() {
                more = true;
            }
            if !more {
                break;
            }
        }
    }
}

/// Forwards each device's `State` as [`NetworkSignal::Changed`]. Per-device tasks cover
/// `ethernet_enabled` and announce Wi-Fi disconnects before `ActiveAccessPoint` catches up.
/// zbus emits the cached current value once, priming the first snapshot without a startup read.
fn spawn_device_state_forwarder(
    device: DeviceProxy<'static>,
    events: UnboundedSender<NetworkSignal>,
) -> tokio::task::JoinHandle<()> {
    crate::task::spawn(async move {
        forward_until_closed(device.receive_state_changed().await, events, NetworkSignal::Changed).await;
    })
}

/// Forwards manager-wide properties used by `NetworkState`: radio switches, the default route
/// and connectivity.
/// Device tasks cannot cover them; networking can switch off while devices stay put, and the route
/// can move between two activated devices.
/// An `ActiveConnections` change also sets `activity`, as [`super::activation::forward_active_changes`] does.
pub(super) fn spawn_manager_forwarder(
    nm: NetworkManagerProxy<'static>,
    events: UnboundedSender<NetworkSignal>,
    activity: Arc<AtomicBool>,
) {
    crate::task::spawn(async move {
        let activations = nm.receive_active_connections_changed().await;
        // `stream_select!` can re-poll a stream that already ended, so each input is fused.
        let changes = stream_select!(
            nm.receive_wireless_enabled_changed().await.map(drop).fuse(),
            nm.receive_networking_enabled_changed().await.map(drop).fuse(),
            nm.receive_primary_connection_changed().await.map(drop).fuse(),
            nm.receive_connectivity_changed().await.map(drop).fuse(),
            nm.receive_connectivity_check_available_changed().await.map(drop).fuse(),
            nm.receive_connectivity_check_enabled_changed().await.map(drop).fuse(),
            activations.map(move |_| activity.store(true, Ordering::Relaxed)).fuse()
        );
        forward_until_closed(changes, events, NetworkSignal::Changed).await;
    });
}

/// Whether NetworkManager, as `owner` last named it, sent `message`. The bus applies a `sender`
/// rule to broadcasts only, and zbus cannot match a well-known name, so a signal sent to the
/// Supervisor directly lands on a match-rule stream too.
fn sent_by_nm(owner: &Mutex<Option<OwnedUniqueName>>, message: &zbus::Message) -> bool {
    let owner = owner.lock().expect("mutex poisoned");
    matches!((owner.as_deref(), message.header().sender()), (Some(owner), Some(sender)) if owner == sender)
}

/// Forwards each broadcast `rule` matches as `signal(message)`, when NetworkManager sent it.
pub(super) async fn forward_nm_signal(
    connection: &zbus::Connection,
    nm_owner: Arc<Mutex<Option<OwnedUniqueName>>>,
    rule: &'static str,
    events: UnboundedSender<NetworkSignal>,
    signal: impl Fn(&zbus::Message) -> Option<NetworkSignal> + Send + 'static,
) {
    let match_rule = zbus::MatchRule::try_from(rule).expect("a valid match rule");
    // A bus call here would stall the connection's reader once a flood fills the stream's queue.
    let stream = match zbus::MessageStream::for_match_rule(match_rule, connection, None).await {
        Ok(stream) => stream,
        Err(err) => return error!("failed to subscribe to {rule}; those changes need a restart: {err}"),
    };
    let mut signals = Box::pin(stream.filter_map(move |message| {
        let message = message.ok().filter(|message| sent_by_nm(&nm_owner, message));
        std::future::ready(message.and_then(|message| signal(&message)))
    }));
    crate::task::spawn(async move {
        while let Some(signal) = signals.next().await
            && events.send(signal).is_ok()
        {}
    });
}

/// Sends `signal` for each item of an added/removed subscription pair, such as `DeviceAdded` and
/// `DeviceRemoved`, until both end or the receiver does. A failed subscription is logged: changes
/// it would have reported need a restart.
pub(super) fn forward<A, B>(
    subscribed: zbus::Result<(A, B)>,
    signal: NetworkSignal,
    events: UnboundedSender<NetworkSignal>,
) where
    A: Stream + Unpin + Send + 'static,
    B: Stream + Unpin + Send + 'static,
{
    let (added, removed) = match subscribed {
        Ok(streams) => streams,
        Err(err) => {
            return error!("failed to subscribe for {signal:?}; those changes need a restart: {err}");
        }
    };
    crate::task::spawn(forward_until_closed(stream::select(added.map(drop), removed.map(drop)), events, signal));
}

impl NetworkController {
    /// Rescans devices and restarts their watchers, new before old so no change falls in a gap.
    /// Skips the restart when the Wi-Fi and wired paths are unchanged, as for most veth, bridge and
    /// VPN additions. `restarted` rebinds anyway: the old proxies cache a dead daemon's properties.
    pub(super) async fn refresh_devices(&self, restarted: bool) {
        let (wifi, ethernet) = match resolve_devices(&self.connection, &self.nm).await {
            Ok(found) => found,
            Err(err) => {
                warn!("failed to rescan devices: {err}");
                return;
            }
        };
        let unchanged = {
            let current = self.devices.lock().expect("mutex poisoned");
            current.wifi.iter().map(|wifi| &wifi.device_path).eq(wifi.iter().map(|wifi| &wifi.device_path))
                && current.ethernet.iter().map(|device| &device.path).eq(ethernet.iter().map(|device| &device.path))
        };
        if unchanged && !restarted {
            return;
        }
        debug!("device set changed: wifi={} ethernet={}", wifi.len(), ethernet.len());
        let watchers = watch_devices(&self.connection, &wifi, &ethernet, &self.events);
        let live: Vec<String> = wifi.iter().map(|device| device.id.clone()).collect();
        *self.devices.lock().expect("mutex poisoned") = Devices { wifi, ethernet, _watchers: watchers };
        self.access_points.lock().expect("mutex poisoned").retain(|id, _| live.contains(id));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::capabilities::test_support::{PrivateBus, private_bus, within};

    pub(crate) async fn method_call_monitor(bus: &PrivateBus) -> zbus::MessageStream {
        let monitor = bus.connection().await;
        let dbus = "org.freedesktop.DBus";
        monitor
            .call_method(
                Some(dbus),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus.Monitoring"),
                "BecomeMonitor",
                &(&["type='method_call'"][..], 0u32),
            )
            .await
            .unwrap();
        zbus::MessageStream::from(monitor)
    }

    pub(crate) async fn collect_method_calls(
        monitor: &mut zbus::MessageStream,
        barrier: &zbus::Connection,
    ) -> HashMap<String, usize> {
        tokio::task::yield_now().await;
        zbus::fdo::DBusProxy::new(barrier).await.unwrap().get_id().await.unwrap();
        let mut counts = HashMap::new();
        within(async {
            while let Some(Ok(message)) = monitor.next().await {
                let header = message.header();
                if header.message_type() != zbus::message::Type::MethodCall {
                    continue;
                }
                let member = header.member().map(|m| m.as_str().to_owned()).unwrap_or_default();
                if member == "GetId" && header.path().map(|p| p.as_str()) == Some("/org/freedesktop/DBus") {
                    break;
                }
                *counts.entry(member).or_insert(0) += 1;
            }
        })
        .await;
        counts
    }

    struct FakeNmDevices {
        devices: std::sync::Mutex<Vec<OwnedObjectPath>>,
        connectivity: u32,
        check_available: bool,
        check_enabled: bool,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl FakeNmDevices {
        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn connectivity(&self) -> u32 {
            self.connectivity
        }

        #[zbus(property)]
        fn connectivity_check_available(&self) -> bool {
            self.check_available
        }

        #[zbus(property)]
        fn connectivity_check_enabled(&self) -> bool {
            self.check_enabled
        }

        fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.lock().unwrap().clone()
        }
    }

    struct FakeWireless;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
    impl FakeWireless {
        #[zbus(property)]
        fn active_access_point(&self) -> OwnedObjectPath {
            crate::capabilities::network::root_object_path().into()
        }

        #[zbus(property)]
        fn last_scan(&self) -> i64 {
            1
        }
    }

    pub(crate) struct FakeDevice(u32, String, pub(crate) AtomicUsize, Arc<AtomicUsize>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl FakeDevice {
        #[zbus(property)]
        fn device_type(&self) -> u32 {
            self.0
        }

        #[zbus(property)]
        fn interface(&self) -> String {
            self.1.clone()
        }

        #[zbus(property)]
        fn state(&self) -> u32 {
            self.3.fetch_add(1, Ordering::SeqCst);
            self.2.load(Ordering::SeqCst) as u32
        }
    }

    fn dev_path(name: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!("/org/freedesktop/NetworkManager/Devices/{name}")).unwrap()
    }

    async fn drain_signals(
        signals: &mut tokio::sync::mpsc::UnboundedReceiver<NetworkSignal>,
        mut changed: usize,
        mut scans: usize,
    ) {
        while changed > 0 || scans > 0 {
            match within(signals.recv()).await {
                Some(NetworkSignal::Changed) if changed > 0 => changed -= 1,
                Some(NetworkSignal::ScanCompleted(_)) if scans > 0 => scans -= 1,
                other => panic!("unexpected signal while draining: {other:?}"),
            }
        }
    }

    pub(crate) async fn serve_devices(
        bus: &PrivateBus,
        specs: &[(&str, u32, &str)],
    ) -> (zbus::Connection, Vec<OwnedObjectPath>, Vec<Arc<AtomicUsize>>) {
        let paths: Vec<_> = specs.iter().map(|(name, ..)| dev_path(name)).collect();
        let nm_devices = FakeNmDevices {
            devices: std::sync::Mutex::new(paths.clone()),
            connectivity: 4,
            check_available: true,
            check_enabled: true,
        };
        let mut builder = bus.builder().serve_at("/org/freedesktop/NetworkManager", nm_devices).unwrap();
        let mut reads = Vec::new();
        for ((name, kind, iface), path) in specs.iter().zip(&paths) {
            let count = Arc::new(AtomicUsize::new(0));
            reads.push(Arc::clone(&count));
            if *name != "gone" {
                builder = builder
                    .serve_at(path.clone(), FakeDevice(*kind, (*iface).into(), AtomicUsize::new(30), count))
                    .unwrap();
                if *kind == DEVICE_TYPE_WIFI {
                    builder = builder.serve_at(path.clone(), FakeWireless).unwrap();
                }
            }
        }
        let nm_conn = builder.name("org.freedesktop.NetworkManager").unwrap().build().await.unwrap();
        (nm_conn, paths, reads)
    }

    #[tokio::test]
    async fn connectivity_and_its_check_follow_networkmanager() {
        use shared::state::network::Connectivity;
        let bus = private_bus().await;
        let (nm_conn, ..) = serve_devices(&bus, &[]).await;
        let (events, mut signals) = tokio::sync::mpsc::unbounded_channel();
        let network = NetworkController::new(bus.connection().await, events, tokio::sync::mpsc::unbounded_channel().0)
            .await
            .unwrap();
        // One startup signal per manager property the fake serves, so each later one is a change.
        drain_signals(&mut signals, 4, 0).await;
        let state = network.handle_signal(NetworkSignal::Changed).await;
        assert_eq!((state.connectivity, state.connectivity_check), (Connectivity::Full, true));

        let nm =
            nm_conn.object_server().interface::<_, FakeNmDevices>("/org/freedesktop/NetworkManager").await.unwrap();
        nm.get_mut().await.connectivity = 2;
        nm.get().await.connectivity_changed(nm.signal_emitter()).await.unwrap();
        let state = network.handle_signal(within(signals.recv()).await.unwrap()).await;
        assert_eq!((state.connectivity, state.connectivity_check), (Connectivity::Portal, true));

        nm.get_mut().await.check_enabled = false;
        nm.get().await.connectivity_check_enabled_changed(nm.signal_emitter()).await.unwrap();
        let state = network.handle_signal(within(signals.recv()).await.unwrap()).await;
        assert!(!state.connectivity_check, "configured but turned off");

        nm.get_mut().await.check_available = false;
        nm.get().await.connectivity_check_available_changed(nm.signal_emitter()).await.unwrap();
        within(signals.recv()).await.unwrap();
        nm.get_mut().await.check_enabled = true;
        nm.get().await.connectivity_check_enabled_changed(nm.signal_emitter()).await.unwrap();
        let state = network.handle_signal(within(signals.recv()).await.unwrap()).await;
        assert!(!state.connectivity_check, "turned on with nothing configured");
    }

    #[tokio::test]
    async fn resolve_devices_probes_uncached_preserves_order_and_defers_retained_cache() {
        let bus = private_bus().await;
        let specs = [
            ("veth0", 14, "v0"),
            ("eth0", DEVICE_TYPE_ETHERNET, "eth0"),
            ("wlan_empty", DEVICE_TYPE_WIFI, ""),
            ("wlan0", DEVICE_TYPE_WIFI, "wlan0"),
            ("wlan_dup", DEVICE_TYPE_WIFI, "wlan0"),
            ("gone", DEVICE_TYPE_ETHERNET, "gone"),
            ("eth1", DEVICE_TYPE_ETHERNET, "eth1"),
            ("veth1", 32, "lo"),
        ];
        let (nm_conn, paths, reads) = serve_devices(&bus, &specs).await;
        let conn = bus.connection().await;
        let nm = NetworkManagerProxy::new(&conn).await.unwrap();
        let mut monitor = method_call_monitor(&bus).await;

        let (wifi, ethernet) = resolve_devices(&conn, &nm).await.unwrap();
        let calls = collect_method_calls(&mut monitor, &conn).await;

        assert_eq!(wifi.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["wlan0"]);
        assert_eq!(
            ethernet.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(),
            [paths[1].as_str(), paths[6].as_str()]
        );
        assert_eq!(calls.get("GetAll").copied().unwrap_or(0), 0, "{calls:?}");
        assert_eq!(calls.get("AddMatch").copied().unwrap_or(0), 0, "{calls:?}");
        for count in &reads {
            assert_eq!(count.load(Ordering::SeqCst), 0, "lazy proxy must not read State before use");
        }

        // Watching retained devices initializes each retained proxy once and delivers updates.
        let (events, mut signals) = tokio::sync::mpsc::unbounded_channel();
        let _watchers = watch_devices(&conn, &wifi, &ethernet, &events);
        drain_signals(&mut signals, 4, 1).await;
        let watch_calls = collect_method_calls(&mut monitor, &conn).await;
        assert_eq!(watch_calls.get("GetAll").copied().unwrap_or(0), 4, "{watch_calls:?}");
        for idx in [0, 2, 4, 5, 7] {
            assert_eq!(reads[idx].load(Ordering::SeqCst), 0);
        }
        for idx in [1, 3, 6] {
            assert_eq!(reads[idx].load(Ordering::SeqCst), 1);
        }

        let iface = nm_conn.object_server().interface::<_, FakeDevice>(paths[1].clone()).await.unwrap();
        iface.get().await.2.store(100, Ordering::SeqCst);
        iface.get().await.state_changed(iface.signal_emitter()).await.unwrap();
        assert!(matches!(within(signals.recv()).await, Some(NetworkSignal::Changed)));
        assert_eq!(ethernet[0].device.state().await.unwrap(), 100);
    }
}
