//! Individual UPower batteries outside the system supply, and the system batteries' health from the
//! same reads.

use std::collections::HashMap;

use futures_util::StreamExt;
use shared::state::battery::{BatteryStatus, ChargeThreshold, PeripheralBattery};
use shared::{debug, error};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::controller::{DISPLAY_DEVICE, device_properties, from_upower, get};
use crate::capabilities::{forward_until_closed, properties_proxy};

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
pub(crate) trait UPower {
    /// `OnBattery` is a manager-wide answer across all UPower supplies, not a device property. This
    /// matters for a docked laptop with two mains adapters; UPower aggregates it.
    #[zbus(property)]
    fn on_battery(&self) -> zbus::Result<bool>;
    fn enumerate_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    #[zbus(signal)]
    fn device_added(&self, device: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    fn device_removed(&self, device: OwnedObjectPath) -> zbus::Result<()>;
}

struct Watch {
    properties: zbus::fdo::PropertiesProxy<'static>,
    forwarder: JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

fn kind(number: u32) -> &'static str {
    #[rustfmt::skip]
    const KINDS: [&str; 29] = [
        "unknown", "line_power", "battery", "ups", "monitor", "mouse", "keyboard", "pda", "phone", "media_player",
        "tablet", "computer", "gaming_input", "pen", "touchpad", "modem", "network", "headset", "speakers",
        "headphones", "video", "other_audio", "remote_control", "printer", "scanner", "camera", "wearable", "toy",
        "bluetooth-generic",
    ];
    KINDS.get(number as usize).copied().unwrap_or("other")
}

fn level(number: u32) -> Option<&'static str> {
    const LEVELS: [Option<&str>; 9] =
        [Some("unknown"), None, None, Some("low"), Some("critical"), None, Some("normal"), Some("high"), Some("full")];
    LEVELS.get(number as usize).copied().flatten()
}

fn from_properties(id: &str, all: &HashMap<String, OwnedValue>) -> Option<PeripheralBattery> {
    if id == DISPLAY_DEVICE {
        return None;
    }
    let reported_type = get::<u32>(all, "Type");
    let device_type = reported_type.unwrap_or(0);
    let power_supply = get::<bool>(all, "PowerSupply");
    if device_type == 1
        || (reported_type.is_some() && power_supply == Some(true))
        || (device_type == 2 && power_supply != Some(false))
    {
        return None;
    }
    if device_type == 2 && get::<bool>(all, "IsPresent") == Some(false) {
        return None;
    }
    let battery_level = reported_type.and_then(|_| get::<u32>(all, "BatteryLevel"));
    let level = battery_level.and_then(level).map(str::to_string);
    let percent = reported_type
        .and_then(|_| get::<f64>(all, "Percentage"))
        .filter(|p| battery_level.is_none_or(|level| level == 1) && (0.0..=100.0).contains(p));
    let name = ["Model", "Vendor"]
        .into_iter()
        .find_map(|key| get::<&str>(all, key).filter(|name| !name.is_empty()))
        .unwrap_or_else(|| id.rsplit('/').next().unwrap_or(id))
        .to_string();
    Some(PeripheralBattery {
        id: id.to_string(),
        name,
        kind: kind(device_type).to_string(),
        percent: percent.map(|p| p.round() as u8),
        level,
        state: reported_type.and_then(|_| get::<u32>(all, "State")).map(from_upower).unwrap_or(BatteryStatus::Unknown),
        icon: get::<&str>(all, "IconName").filter(|icon| !icon.is_empty()).map(str::to_string),
    })
}

fn is_system_battery(id: &str, all: &HashMap<String, OwnedValue>) -> bool {
    id != DISPLAY_DEVICE
        && get::<u32>(all, "Type") == Some(2)
        && get::<bool>(all, "PowerSupply") == Some(true)
        && get::<bool>(all, "IsPresent") == Some(true)
}

/// A present system battery's `EnergyFull` and `EnergyFullDesign`, both reported. The display
/// device leaves `Capacity` at `0`, so health comes from the real batteries.
fn system_energy(id: &str, all: &HashMap<String, OwnedValue>) -> Option<(f64, f64)> {
    if !is_system_battery(id, all) {
        return None;
    }
    let energy = (get::<f64>(all, "EnergyFull")?, get::<f64>(all, "EnergyFullDesign")?);
    (energy.0 > 0.0 && energy.1 > 0.0).then_some(energy)
}

/// A present system battery's charge threshold, or `None` when UPower lacks the properties.
fn system_charge_threshold(id: &str, all: &HashMap<String, OwnedValue>) -> Option<ChargeThreshold> {
    if !is_system_battery(id, all) {
        return None;
    }
    Some(ChargeThreshold {
        supported: get::<bool>(all, "ChargeThresholdSupported")?,
        enabled: get::<bool>(all, "ChargeThresholdEnabled")?,
        start: get::<u32>(all, "ChargeStartThreshold")?.min(100) as u8,
        end: get::<u32>(all, "ChargeEndThreshold")?.min(100) as u8,
    })
}

/// Combined health of every system battery, weighted by design energy, as UPower rounds `Capacity`.
fn health((full, design): (f64, f64)) -> Option<u8> {
    let percent = full / design * 100.0;
    percent.is_finite().then(|| percent.clamp(0.0, 100.0).round() as u8)
}

/// What [`run`] sends: peripherals, combined [`health`], and the first system battery's charge
/// threshold with the D-Bus path `enable_charge_threshold` calls.
#[derive(Default)]
pub(super) struct Readings {
    pub(super) peripherals: Vec<PeripheralBattery>,
    pub(super) health: Option<u8>,
    pub(super) charge_threshold: Option<ChargeThreshold>,
    pub(super) threshold_device: Option<OwnedObjectPath>,
}

async fn watch(
    connection: &zbus::Connection,
    path: &OwnedObjectPath,
    changed: UnboundedSender<()>,
) -> zbus::Result<Watch> {
    let properties = properties_proxy(connection, "org.freedesktop.UPower", path.clone()).await?;
    let stream = properties.receive_properties_changed().await?;
    let forwarder = crate::task::spawn(forward_until_closed(stream, changed, ()));
    Ok(Watch { properties, forwarder })
}

/// ponytail: O(n) GetAll per change; above 32 devices, cache reads by path.
async fn refresh(
    upower: &UPowerProxy<'static>,
    connection: &zbus::Connection,
    watches: &mut HashMap<OwnedObjectPath, Watch>,
    changed: &UnboundedSender<()>,
    updates: &UnboundedSender<Readings>,
) {
    let mut paths = match upower.enumerate_devices().await {
        Ok(paths) => paths,
        Err(err) => {
            debug!("UPower device enumeration failed: {err}");
            return;
        }
    };
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    watches.retain(|path, _| paths.contains(path));
    let mut readings = Readings::default();
    let mut energy = (0.0, 0.0);
    for path in paths {
        if !watches.contains_key(&path) {
            match watch(connection, &path, changed.clone()).await {
                Ok(watch) => {
                    watches.insert(path.clone(), watch);
                }
                Err(err) => {
                    debug!("cannot watch UPower device {path}: {err}");
                    if let Some(device) = from_properties(path.as_str(), &HashMap::new()) {
                        readings.peripherals.push(device);
                    }
                    continue;
                }
            }
        }
        let watch = &watches[&path];
        let all = device_properties(&watch.properties).await;
        if let Some((full, design)) = system_energy(path.as_str(), &all) {
            energy = (energy.0 + full, energy.1 + design);
        }
        // ponytail: first system battery by path only; dual-battery laptops show and toggle BAT0.
        // Upgrade: per-battery list, or call EnableChargeThreshold on each.
        if readings.charge_threshold.is_none()
            && let Some(threshold) = system_charge_threshold(path.as_str(), &all)
        {
            readings.charge_threshold = Some(threshold);
            readings.threshold_device = Some(path.clone());
        }
        if let Some(device) = from_properties(path.as_str(), &all) {
            readings.peripherals.push(device);
        }
    }
    readings.health = health(energy);
    let _ = updates.send(readings);
}

pub(super) async fn run(connection: zbus::Connection, updates: UnboundedSender<Readings>) {
    let upower = match UPowerProxy::builder(&connection).build().await {
        Ok(proxy) => proxy,
        Err(err) => {
            error!("cannot watch UPower devices: {err}");
            return;
        }
    };
    let Ok(mut added) = upower.receive_device_added().await else {
        error!("cannot subscribe to UPower DeviceAdded; giving up on peripherals");
        return;
    };
    let Ok(mut removed) = upower.receive_device_removed().await else {
        error!("cannot subscribe to UPower DeviceRemoved; giving up on peripherals");
        return;
    };
    let Ok(mut owners) = upower.inner().receive_owner_changed().await else {
        error!("cannot watch who owns org.freedesktop.UPower; giving up on peripherals");
        return;
    };
    let (changed, mut device_changes) = tokio::sync::mpsc::unbounded_channel();
    let mut watches = HashMap::new();
    // ponytail: a failed enumeration waits for the next device or owner signal; upgrade: retry on a backoff.
    loop {
        refresh(&upower, &connection, &mut watches, &changed, &updates).await;
        if updates.is_closed() {
            return;
        }
        tokio::select! {
            _ = updates.closed() => return,
            Some(_) = added.next() => {},
            Some(_) = removed.next() => {},
            Some(_) = device_changes.recv() => {},
            Some(_) = owners.next() => {
                watches.clear();
                if updates.send(Readings::default()).is_err() { return; }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    use super::super::fixtures::{FakeDevice, FakeUPower, MOUSE, serve};
    use crate::capabilities::test_support::{private_bus, properties, within};

    #[test]
    fn skips_system_supplies_and_keeps_unknown_percentage_absent() {
        let supply = properties(&[
            ("Type", 2u32.into()),
            ("PowerSupply", true.into()),
            ("IsPresent", true.into()),
            ("Percentage", 70.0f64.into()),
            ("EnergyFull", 38.4f64.into()),
            ("EnergyFullDesign", 42.0f64.into()),
        ]);
        assert_eq!(from_properties("/battery_BAT0", &supply), None);
        assert_eq!(system_energy("/battery_BAT0", &supply).and_then(health), Some(91));
        assert_eq!(system_energy(DISPLAY_DEVICE, &supply), None, "the display device sums the real ones");
        assert_eq!(health((44.0, 42.0)), Some(100), "a new battery can beat its design");
        assert_eq!(health((0.0, 0.0)), None, "no system battery");
        let mouse = properties(&[
            ("Type", 5u32.into()),
            ("Model", "Mouse".into()),
            ("BatteryLevel", 3u32.into()),
            ("Percentage", 80.0f64.into()),
        ]);
        assert_eq!(from_properties(DISPLAY_DEVICE, &mouse), None);
        let battery = from_properties("/mouse_1", &mouse).unwrap();
        assert_eq!(
            (battery.name.as_str(), battery.kind.as_str(), battery.percent, battery.level.as_deref()),
            ("Mouse", "mouse", None, Some("low"))
        );
        let unreadable = properties(&[("Type", 5u32.into()), ("Model", "Mouse".into())]);
        let battery = from_properties("/mouse_2", &unreadable).unwrap();
        assert_eq!((battery.percent, battery.level), (None, None));
        let unknown =
            properties(&[("Type", 5u32.into()), ("BatteryLevel", 0u32.into()), ("Percentage", 0.0f64.into())]);
        let battery = from_properties("/mouse_3", &unknown).unwrap();
        assert_eq!((battery.percent, battery.level.as_deref()), (None, Some("unknown")));
        let use_percent =
            properties(&[("Type", 5u32.into()), ("BatteryLevel", 1u32.into()), ("Percentage", 0.0f64.into())]);
        assert_eq!(from_properties("/mouse_4", &use_percent).unwrap().percent, Some(0));
        assert_eq!(kind(28), "bluetooth-generic");
        let missing_type = properties(&[("Percentage", 44.0f64.into()), ("BatteryLevel", 3u32.into())]);
        let missing_type = from_properties("/mouse_5", &missing_type).unwrap();
        assert_eq!((missing_type.kind.as_str(), missing_type.percent, missing_type.level), ("unknown", None, None));
        let line = properties(&[("Type", 1u32.into()), ("Percentage", 50.0f64.into())]);
        assert_eq!(from_properties("/line_AC", &line), None);
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1, 100.1] {
            let properties = properties(&[("Type", 5u32.into()), ("Percentage", value.into())]);
            assert_eq!(from_properties("/mouse", &properties).unwrap().percent, None, "Percentage = {value}");
        }
        assert_eq!(system_charge_threshold("/battery_BAT0", &supply), None);
        for key in ["EnergyFull", "EnergyFullDesign"] {
            let mut zero = supply.clone();
            zero.insert(key.into(), 0.0f64.into());
            assert_eq!(system_energy("/battery_BAT0", &zero), None);
        }
        let mut with_threshold = supply.clone();
        with_threshold.extend(properties(&[
            ("ChargeThresholdSupported", true.into()),
            ("ChargeThresholdEnabled", true.into()),
            ("ChargeStartThreshold", 75u32.into()),
            ("ChargeEndThreshold", 120u32.into()),
        ]));
        let expected = ChargeThreshold { supported: true, enabled: true, start: 75, end: 100 };
        assert_eq!(system_charge_threshold("/battery_BAT0", &with_threshold), Some(expected));
        assert_eq!(system_charge_threshold(DISPLAY_DEVICE, &with_threshold), None);
    }

    async fn next_matching(
        updates: &mut mpsc::UnboundedReceiver<Readings>,
        matches: impl Fn(&[PeripheralBattery]) -> bool,
    ) -> Vec<PeripheralBattery> {
        loop {
            let next = within(updates.recv()).await.unwrap().peripherals;
            if matches(&next) {
                return next;
            }
        }
    }

    #[tokio::test]
    async fn device_add_change_remove_and_owner_restart_replace_the_list() {
        let bus = private_bus().await;
        let first = serve(&bus, Vec::new(), FakeDevice::default(), 80.0).await;
        let (tx, mut updates) = mpsc::unbounded_channel();
        let follower = tokio::spawn(run(bus.connection().await, tx));
        within(updates.recv()).await.unwrap();

        {
            let service = first.object_server().interface::<_, FakeUPower>("/org/freedesktop/UPower").await.unwrap();
            let path = OwnedObjectPath::try_from(MOUSE).unwrap();
            service.get_mut().await.paths.push(path.clone());
            FakeUPower::device_added(service.signal_emitter(), path.clone()).await.unwrap();
            next_matching(&mut updates, |list| list.first().is_some_and(|d| d.percent == Some(80))).await;

            service.get_mut().await.paths.clear();
            FakeUPower::device_removed(service.signal_emitter(), path.clone()).await.unwrap();
            next_matching(&mut updates, |list| list.is_empty()).await;

            service.get_mut().await.paths.push(path.clone());
            FakeUPower::device_added(service.signal_emitter(), path).await.unwrap();
            next_matching(&mut updates, |list| list.len() == 1).await;
        }
        drop(first);
        next_matching(&mut updates, |list| list.is_empty()).await;

        let second = serve(&bus, vec![OwnedObjectPath::try_from(MOUSE).unwrap()], FakeDevice::default(), 25.0).await;
        next_matching(&mut updates, |list| list.first().is_some_and(|d| d.percent == Some(25))).await;
        let mouse = second.object_server().interface::<_, FakeDevice>(MOUSE).await.unwrap();
        mouse.get_mut().await.percentage = 35.0;
        mouse.get().await.percentage_changed(mouse.signal_emitter()).await.unwrap();
        next_matching(&mut updates, |list| list.first().is_some_and(|d| d.percent == Some(35))).await;

        second.object_server().remove::<FakeDevice, _>(MOUSE).await.unwrap();
        let upower = second.object_server().interface::<_, FakeUPower>("/org/freedesktop/UPower").await.unwrap();
        FakeUPower::device_added(upower.signal_emitter(), OwnedObjectPath::try_from(MOUSE).unwrap()).await.unwrap();
        let unreadable = next_matching(&mut updates, |list| list.first().is_some_and(|d| d.kind == "unknown")).await;
        assert_eq!((unreadable[0].percent, unreadable[0].level.as_deref()), (None, None));

        follower.abort();
    }
}
