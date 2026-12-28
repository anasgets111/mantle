//! Device registry: per-object/adapter/ObjectManager D-Bus signal forwarders that keep
//! [`super::BluetoothState`]'s device lists in sync.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::{StreamExt, stream, stream_select};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use zbus::zvariant::OwnedObjectPath;

use shared::{debug, error, info, warn};

use super::BluetoothSignal;
use super::agent::{PromptSlot, answer, register_with_bluez};
use super::proxies::{Adapter1Proxy, Battery1Proxy, Device1Proxy, ObjectManagerStreams};
use crate::capabilities::{bind, forward_until_closed};
use crate::task::AbortOnDrop;

/// One tracked `Device1`. Cache `mac` at registration so write actions resolve it with a
/// synchronous `HashMap` scan, without `.await` in the hot path. Dropped on
/// `InterfacesRemoved`, which ends its forwarder so it cannot poll a gone object.
pub(super) struct DeviceEntry {
    pub(super) mac: String,
    pub(super) device: Device1Proxy<'static>,
    pub(super) battery: Option<Battery1Proxy<'static>>,
    pub(super) _forwarder: AbortOnDrop,
}

#[cfg(test)]
impl DeviceEntry {
    /// `mac` at `path`, without a battery or a running forwarder.
    pub(super) async fn idle(connection: &zbus::Connection, path: OwnedObjectPath, mac: &str) -> Self {
        let device = bind(connection, path).await.unwrap();
        DeviceEntry { mac: mac.into(), device, battery: None, _forwarder: AbortOnDrop(tokio::spawn(async {})) }
    }
}

pub(super) type DeviceRegistry = Arc<Mutex<HashMap<OwnedObjectPath, DeviceEntry>>>;

/// The adapter in use and the task watching its properties.
pub(super) struct BoundAdapter {
    path: OwnedObjectPath,
    pub(super) proxy: Adapter1Proxy<'static>,
    _forwarder: AbortOnDrop,
}

/// The one adapter slot, filled and emptied by the `ObjectManager` forwarder.
pub(super) type AdapterSlot = Arc<Mutex<Option<BoundAdapter>>>;

/// Binds `path` as the adapter unless one is already in use, starts its property forwarder, and
/// pushes [`BluetoothSignal::AdapterChanged`]. The first adapter wins, as it did at startup.
async fn adopt_adapter(
    connection: &zbus::Connection,
    slot: &AdapterSlot,
    path: OwnedObjectPath,
    events: &UnboundedSender<BluetoothSignal>,
) {
    if slot.lock().expect("mutex poisoned").is_some() {
        return;
    }
    let proxy = match bind::<Adapter1Proxy>(connection, path.clone()).await {
        Ok(proxy) => proxy,
        Err(err) => {
            warn!("failed to bind adapter {path}: {err}");
            return;
        }
    };
    debug!("using adapter {path}");
    let forwarder = AbortOnDrop(spawn_adapter_signal_forwarder(proxy.clone(), events.clone()));
    *slot.lock().expect("mutex poisoned") = Some(BoundAdapter { path, proxy, _forwarder: forwarder });
    let _ = events.send(BluetoothSignal::AdapterChanged);
}

/// Empties the slot when BlueZ removes the adapter in use, stops its forwarder, and pushes
/// [`BluetoothSignal::AdapterChanged`]. Returns whether the tracked adapter was removed.
fn release_adapter(slot: &AdapterSlot, path: &OwnedObjectPath, events: &UnboundedSender<BluetoothSignal>) -> bool {
    let released = slot.lock().expect("mutex poisoned").take_if(|adapter| &adapter.path == path).is_some();
    if released {
        info!("adapter {path} was removed");
        let _ = events.send(BluetoothSignal::AdapterChanged);
        return true;
    }
    false
}

/// Binds `path` as `Device1`, caches `Address`, optionally binds `Battery1`, starts its forwarder,
/// and inserts it into `devices`. Logs and skips any D-Bus failure without a partial entry.
async fn register_device(
    connection: &zbus::Connection,
    devices: &DeviceRegistry,
    path: OwnedObjectPath,
    has_battery: bool,
    events: UnboundedSender<BluetoothSignal>,
) {
    let device = match bind::<Device1Proxy>(connection, path.clone()).await {
        Ok(device) => device,
        Err(err) => {
            debug!("failed to bind device {path}: {err}");
            return;
        }
    };
    let mac = match device.address().await {
        Ok(mac) => mac,
        Err(err) => {
            debug!("failed to read Address for device {path}: {err}");
            return;
        }
    };
    let battery = if has_battery {
        match bind::<Battery1Proxy>(connection, path.clone()).await {
            Ok(battery) => Some(battery),
            Err(err) => {
                debug!("failed to bind Battery1 for device {path} ({mac}): {err}");
                None
            }
        }
    } else {
        None
    };
    let forwarder = AbortOnDrop(spawn_device_signal_forwarder(device.clone(), battery.clone(), events));
    // BlueZ can emit a second `InterfacesAdded` for an existing path when GATT adds `Battery1`.
    // The replaced entry's forwarder ends with it.
    let entry = DeviceEntry { mac, device, battery, _forwarder: forwarder };
    devices.lock().expect("mutex poisoned").insert(path, entry);
}

/// Adopts an `Adapter1` and registers a `Device1` at `path`, given what `has` says BlueZ reports
/// there. Returns whether the device registry changed. Serves both `GetManagedObjects` hydration
/// and `InterfacesAdded`, which reports only newly added interfaces: BlueZ commonly adds `Device1`
/// on pair/connect and `Battery1` after GATT discovery, and re-registering a tracked device binds
/// both and aborts its battery-less forwarder.
async fn track_interfaces(
    connection: &zbus::Connection,
    devices: &DeviceRegistry,
    adapter: &AdapterSlot,
    path: OwnedObjectPath,
    has: impl Fn(&str) -> bool,
    events: &UnboundedSender<BluetoothSignal>,
) -> bool {
    if has("org.bluez.Adapter1") {
        adopt_adapter(connection, adapter, path.clone(), events).await;
    }
    let has_battery = has("org.bluez.Battery1");
    // A battery-only event without a prior `Device1` has nothing to attach to.
    let tracked = has_battery && devices.lock().expect("mutex poisoned").contains_key(&path);
    if !has("org.bluez.Device1") && !tracked {
        return false;
    }
    register_device(connection, devices, path, has_battery, events.clone()).await;
    true
}

/// Forwards `Connected`/`Paired`/`Alias`/`Class`/`Blocked` and, when present, `Battery1.Percentage` changes as
/// [`BluetoothSignal::DeviceRegistryChanged`] until the connection drops. One per device,
/// aborted on `InterfacesRemoved`.
///
/// An absent `battery` merges an empty stream, so the registry still holds one `JoinHandle`.
fn spawn_device_signal_forwarder(
    device: Device1Proxy<'static>,
    battery: Option<Battery1Proxy<'static>>,
    events: UnboundedSender<BluetoothSignal>,
) -> JoinHandle<()> {
    crate::task::spawn(async move {
        let percentage = match &battery {
            Some(battery) => Some(battery.receive_percentage_changed().await.map(drop)),
            None => None,
        };
        // `stream_select!` can re-poll a stream that already ended, so each input is fused.
        let changes = stream_select!(
            device.receive_connected_changed().await.map(drop).fuse(),
            device.receive_paired_changed().await.map(drop).fuse(),
            device.receive_alias_changed().await.map(drop).fuse(),
            device.receive_class_changed().await.map(drop).fuse(),
            device.receive_blocked_changed().await.map(drop).fuse(),
            stream::iter(percentage).flatten().fuse()
        );
        forward_until_closed(changes, events, BluetoothSignal::DeviceRegistryChanged).await;
    })
}

/// BlueZ's objects by path: zbus returns them in random order, and the first adapter wins.
async fn managed_objects(
    object_manager: &zbus::fdo::ObjectManagerProxy<'static>,
) -> zbus::fdo::Result<Vec<<zbus::fdo::ManagedObjects as IntoIterator>::Item>> {
    let mut objects: Vec<_> = object_manager.get_managed_objects().await?.into_iter().collect();
    objects.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    Ok(objects)
}

/// Tracks every adapter and device BlueZ holds now, from one `GetManagedObjects()` (ADR-0030).
pub(super) async fn hydrate(
    object_manager: &zbus::fdo::ObjectManagerProxy<'static>,
    devices: &DeviceRegistry,
    adapter: &AdapterSlot,
    events: &UnboundedSender<BluetoothSignal>,
) {
    let connection = object_manager.inner().connection();
    match managed_objects(object_manager).await {
        Ok(objects) => {
            for (path, interfaces) in objects {
                let has = |name: &str| interfaces.keys().any(|k| k.as_str() == name);
                track_interfaces(connection, devices, adapter, path, has, events).await;
            }
        }
        Err(err) => error!("GetManagedObjects failed: {err}"),
    }
}

/// Forgets the adapter and every device and stops their forwarders: all of it belonged to a
/// `bluetoothd` that has exited, which sends no `InterfacesRemoved` on the way out.
fn reset(devices: &DeviceRegistry, adapter: &AdapterSlot) {
    adapter.lock().expect("mutex poisoned").take();
    devices.lock().expect("mutex poisoned").clear();
}

/// Mutates `devices` and `adapter` until the streams end. Devices register on `InterfacesAdded`
/// and are removed and aborted on `InterfacesRemoved`, forwarding
/// [`BluetoothSignal::DeviceRegistryChanged`]; an `Adapter1` goes through [`adopt_adapter`] and
/// [`release_adapter`]. When `org.bluez` changes owner everything is [`reset`], the prompt the old
/// `bluetoothd` held comes down, and a new owner is hydrated and given the agent. This task owns
/// mutation so a write command's lookup sees an up-to-date registry.
pub(super) fn spawn_object_manager_forwarder(
    object_manager: zbus::fdo::ObjectManagerProxy<'static>,
    (mut added, mut removed, mut owners): ObjectManagerStreams,
    devices: DeviceRegistry,
    adapter: AdapterSlot,
    prompts: PromptSlot,
    events: UnboundedSender<BluetoothSignal>,
) {
    crate::task::spawn(async move {
        let connection = object_manager.inner().connection().clone();
        loop {
            tokio::select! {
                Some(signal) = added.next() => {
                    let Ok(args) = signal.args() else { continue; };
                    let interfaces = args.interfaces_and_properties();
                    let has = |name: &str| interfaces.keys().any(|k| k.as_str() == name);
                    let path = args.object_path().to_owned().into();
                    if track_interfaces(&connection, &devices, &adapter, path, has, &events).await
                        && events.send(BluetoothSignal::DeviceRegistryChanged).is_err()
                    {
                        break;
                    }
                }
                Some(signal) = removed.next() => {
                    let Ok(args) = signal.args() else { continue; };
                    if args.interfaces().iter().any(|i| i.as_str() == "org.bluez.Adapter1") {
                        let path: OwnedObjectPath = args.object_path().to_owned().into();
                        if release_adapter(&adapter, &path, &events) {
                            match managed_objects(&object_manager).await {
                                Ok(objects) => {
                                    for (candidate, interfaces) in objects {
                                        if candidate != path && interfaces.keys().any(|name| name.as_str() == "org.bluez.Adapter1") {
                                            adopt_adapter(&connection, &adapter, candidate, &events).await;
                                            break;
                                        }
                                    }
                                }
                                Err(err) => warn!("failed to find a replacement adapter: {err}"),
                            }
                        }
                    }
                    let has_device = args.interfaces().iter().any(|i| i.as_str() == "org.bluez.Device1");
                    if has_device {
                        let path: OwnedObjectPath = args.object_path().to_owned().into();
                        devices.lock().expect("mutex poisoned").remove(&path);
                        if events.send(BluetoothSignal::DeviceRegistryChanged).is_err() { break; }
                    } else if args.interfaces().iter().any(|i| i.as_str() == "org.bluez.Battery1") {
                        let path: OwnedObjectPath = args.object_path().to_owned().into();
                        let changed = devices.lock().expect("mutex poisoned").get_mut(&path).is_some_and(|entry| entry.battery.take().is_some());
                        if changed && events.send(BluetoothSignal::DeviceRegistryChanged).is_err() {
                            break;
                        }
                    }
                }
                Some(owner) = owners.next() => {
                    info!("bluetoothd {}", if owner.is_some() { "started" } else { "exited" });
                    reset(&devices, &adapter);
                    answer(&prompts, None, false, Instant::now());
                    if owner.is_some() {
                        hydrate(&object_manager, &devices, &adapter, &events).await;
                        register_with_bluez(&connection).await;
                    }
                    let changed = [
                        BluetoothSignal::AdapterChanged,
                        BluetoothSignal::DeviceRegistryChanged,
                        BluetoothSignal::PairingChanged,
                    ];
                    if changed.into_iter().any(|signal| events.send(signal).is_err()) {
                        break;
                    }
                }
                else => break,
            }
        }
    });
}

/// Forwards adapter `Powered`/`Discovering`/`Discoverable` changes as
/// [`BluetoothSignal::AdapterChanged`], so state follows BlueZ's own writes as well as this
/// controller's.
fn spawn_adapter_signal_forwarder(
    adapter: Adapter1Proxy<'static>,
    events: UnboundedSender<BluetoothSignal>,
) -> JoinHandle<()> {
    crate::task::spawn(async move {
        let changes = stream_select!(
            adapter.receive_powered_changed().await.map(drop).fuse(),
            adapter.receive_discovering_changed().await.map(drop).fuse(),
            adapter.receive_discoverable_changed().await.map(drop).fuse()
        );
        forward_until_closed(changes, events, BluetoothSignal::AdapterChanged).await;
    })
}
