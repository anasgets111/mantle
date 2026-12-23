//! [`BatteryController`] owns `mantle.battery` telemetry and charge-threshold toggling.
//! Module-level behavior is documented in `battery/mod.rs`.

pub use shared::state::battery::{BatteryState, BatteryStatus};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use shared::{debug, error, warn};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::capabilities::{properties_proxy, publish};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

/// UPower's own numbering (`org.freedesktop.UPower.Device.State`). An unknown number is
/// [`BatteryStatus::Unknown`] rather than an error: a future UPower adding an eighth state
/// must not fail this capability.
pub(super) fn from_upower(state: u32) -> BatteryStatus {
    match state {
        1 => BatteryStatus::Charging,
        2 => BatteryStatus::Discharging,
        3 => BatteryStatus::Empty,
        4 => BatteryStatus::FullyCharged,
        5 => BatteryStatus::PendingCharge,
        6 => BatteryStatus::PendingDischarge,
        _ => BatteryStatus::Unknown,
    }
}

/// UPower's `DisplayDevice`, the composite of every battery. Its documented path is fixed, so
/// this reads it directly instead of calling `GetDisplayDevice()`.
pub(crate) const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

const UPOWER_TYPE_BATTERY: u32 = 2;

pub(super) fn get<'a, T: TryFrom<&'a OwnedValue>>(all: &'a HashMap<String, OwnedValue>, name: &str) -> Option<T> {
    all.get(name).and_then(|value| T::try_from(value).ok())
}

#[derive(Clone)]
pub struct BatteryController {
    state: Arc<Mutex<BatteryState>>,
    threshold_device: Arc<Mutex<Option<OwnedObjectPath>>>,
    system_bus: zbus::Connection,
}

impl BatteryController {
    pub fn new(system_bus: zbus::Connection, events: UnboundedSender<()>) -> Self {
        let state = Arc::new(Mutex::new(BatteryState::default()));
        let threshold_device = Arc::new(Mutex::new(None));
        let (peripherals, updates) = mpsc::unbounded_channel();
        crate::task::spawn(super::peripherals::run(system_bus.clone(), peripherals));
        crate::task::spawn(run_battery_task(
            system_bus.clone(),
            Arc::clone(&state),
            Arc::clone(&threshold_device),
            events,
            updates,
        ));
        Self { state, threshold_device, system_bus }
    }

    pub fn snapshot(&self) -> BatteryState {
        self.state.lock().expect("battery state mutex poisoned").clone()
    }

    /// `battery:enable_charge_threshold(enabled)`. Calls UPower's `EnableChargeThreshold` on the
    /// system battery whose `charge_threshold` is reported. Does not mutate state locally; the
    /// `PropertiesChanged` that follows updates `charge_threshold`.
    pub async fn enable_charge_threshold(&self, enabled: bool) {
        let Some(path) = self.threshold_device.lock().expect("battery threshold device mutex poisoned").clone() else {
            debug!("enable_charge_threshold({enabled}) ignored: no system battery reports charge_threshold");
            return;
        };
        if let Err(err) = self
            .system_bus
            .call_method(
                Some("org.freedesktop.UPower"),
                &path,
                Some("org.freedesktop.UPower.Device"),
                "EnableChargeThreshold",
                &(enabled,),
            )
            .await
        {
            warn!("EnableChargeThreshold({enabled}) on {path} failed: {err}");
        }
    }
}

/// A positive duration UPower estimated. `0` means "no answer" on both properties; negatives are
/// not durations.
fn seconds(reported: i64) -> Option<u32> {
    u32::try_from(reported).ok().filter(|seconds| *seconds > 0)
}

/// Reads the whole payload in one `GetAll`. Failed properties keep their defaults rather than stale
/// values, the same rule as `power::controller::read_state`: a live-looking stale number is worse
/// than zero.
async fn read_state(properties: &zbus::fdo::PropertiesProxy<'static>) -> BatteryState {
    from_properties(&device_properties(properties).await)
}

/// One `GetAll` of `org.freedesktop.UPower.Device`; a failure reads as empty.
pub(super) async fn device_properties(properties: &zbus::fdo::PropertiesProxy<'static>) -> HashMap<String, OwnedValue> {
    let interface = zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.UPower.Device");
    properties.get_all(interface).await.unwrap_or_default()
}

/// `IsPresent` alone is true for non-battery display devices, so `Type` and `IsPresent` are checked
/// together.
fn from_properties(all: &HashMap<String, OwnedValue>) -> BatteryState {
    let is_battery = get::<u32>(all, "Type") == Some(UPOWER_TYPE_BATTERY);
    if !is_battery || get::<bool>(all, "IsPresent") != Some(true) {
        return BatteryState::default();
    }

    BatteryState {
        present: true,
        // Round rather than cast: 69.8% would otherwise show 69 for the whole minute before 70.
        percent: get::<f64>(all, "Percentage").unwrap_or(0.0).clamp(0.0, 100.0).round() as u8,
        state: get::<u32>(all, "State").map(from_upower).unwrap_or_default(),
        time_to_empty: get::<i64>(all, "TimeToEmpty").and_then(seconds),
        time_to_full: get::<i64>(all, "TimeToFull").and_then(seconds),
        ..BatteryState::default()
    }
}

/// UPower once emitted a spurious mains `Percentage` of 0 for one push, emptying the pill. After a
/// nonzero reading, retain a mains zero while not draining. A real on-battery zero is
/// indistinguishable from the glitch and passes through.
fn hold_through_glitch(previous: &BatteryState, current: BatteryState) -> BatteryState {
    let draining = matches!(current.state, BatteryStatus::Discharging | BatteryStatus::Empty);
    if current.present && !draining && current.percent == 0 && previous.percent > 0 {
        BatteryState { percent: previous.percent, ..current }
    } else {
        current
    }
}

/// Reads once, pushes, then follows `PropertiesChanged` and owner changes. Every wake re-reads all
/// five fields, as `power::controller` does, keeping them consistent instead of patching one
/// property.
///
/// One `org.freedesktop.DBus.Properties` subscription covers the object. It batches a percentage
/// move and state flip into one message. A UPower that exits or restarts ends no stream, so an owner
/// change re-reads too: no owner fails `GetAll` (not present), a new one answers fresh.
///
/// **No timer, per ADR-0080.** sysfs misses capacity changes the kernel does not announce: a plug
/// event can arrive, then `capacity` fall 69 to 65 with zero `power_supply` uevents. UPower already
/// polls and emits refreshes for other clients.
async fn run_battery_task(
    system_bus: zbus::Connection,
    state: Arc<Mutex<BatteryState>>,
    threshold_device: Arc<Mutex<Option<OwnedObjectPath>>>,
    events: UnboundedSender<()>,
    mut peripheral_updates: UnboundedReceiver<super::peripherals::Readings>,
) {
    // A live `GetAll`, never zbus's property cache: its refresh task listens to the same signal, so
    // our stream can win the race, read the pre-change cache, and leave a newly plugged charger
    // showing `Discharging` until a later property moves.
    //
    // Subscribe before the first read. A cable change during the subscription round trip must not
    // land between a read and a subscription that does not exist yet.
    let properties = match properties_proxy(&system_bus, "org.freedesktop.UPower", DISPLAY_DEVICE).await {
        Ok(proxy) => proxy,
        Err(err) => {
            error!("cannot watch the UPower DisplayDevice for changes ({err}); giving up on it");
            return;
        }
    };
    let Ok(mut changed) = properties.receive_properties_changed().await else {
        error!("cannot subscribe to the UPower DisplayDevice's properties; giving up on it");
        return;
    };

    let Ok(mut owner) = properties.inner().receive_owner_changed().await else {
        error!("cannot watch who owns org.freedesktop.UPower; giving up on the DisplayDevice");
        return;
    };

    let mut previous = read_state(&properties).await;
    *state.lock().expect("battery state mutex poisoned") = previous.clone();
    if events.send(()).is_err() {
        return;
    }

    loop {
        tokio::select! {
            _ = events.closed() => return,
            Some(readings) = peripheral_updates.recv() => {
                previous.peripherals = readings.peripherals;
                previous.health = readings.health;
                previous.charge_threshold = readings.charge_threshold;
                *threshold_device.lock().expect("battery threshold device mutex poisoned") = readings.threshold_device;
                if !publish(&state, &events, previous.clone()) { return; }
                continue;
            }
            Some(_) = changed.next() => {},
            Some(_) = owner.next() => {},
            else => return,
        }
        let current = BatteryState {
            peripherals: previous.peripherals.clone(),
            health: previous.health,
            charge_threshold: previous.charge_threshold,
            ..read_state(&properties).await
        };
        let current = hold_through_glitch(&previous, current);
        previous = current.clone();
        if !publish(&state, &events, current) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::state::battery::ChargeThreshold;

    use tokio::sync::mpsc;
    use zbus::zvariant::OwnedObjectPath;

    use super::super::fixtures::{FakeDevice, MOUSE, SUPPLY, serve};
    use crate::capabilities::test_support::{envelope, private_bus, properties, within};

    #[tokio::test]
    async fn display_and_peripherals_merge_restart_and_stop() {
        let bus = private_bus().await;
        let first = serve(
            &bus,
            [MOUSE, SUPPLY].map(|path| OwnedObjectPath::try_from(path).unwrap()).to_vec(),
            FakeDevice { kind: UPOWER_TYPE_BATTERY, percentage: 70.0, time_to_empty: 3600, time_to_full: 1200 },
            25.0,
        )
        .await;
        let (events, mut changed) = mpsc::unbounded_channel();
        let battery = BatteryController::new(bus.connection().await, events);
        while battery.snapshot().peripherals.is_empty() {
            within(changed.recv()).await.unwrap();
        }
        let snapshot = battery.snapshot();
        assert_eq!(
            (snapshot.percent, snapshot.time_to_empty, snapshot.time_to_full, snapshot.peripherals[0].percent),
            (70, Some(3600), Some(1200), Some(25))
        );
        let initial_threshold = ChargeThreshold { supported: true, enabled: true, start: 75, end: 80 };
        assert_eq!(
            (snapshot.peripherals.len(), snapshot.health, snapshot.charge_threshold),
            (1, Some(91), Some(initial_threshold)),
            "the supply is health and charge_threshold, not a peripheral"
        );
        {
            let display = first.object_server().interface::<_, FakeDevice>(DISPLAY_DEVICE).await.unwrap();
            display.get_mut().await.percentage = 60.0;
            display.get().await.percentage_changed(display.signal_emitter()).await.unwrap();
        }
        while battery.snapshot().percent != 60 {
            within(changed.recv()).await.unwrap();
        }
        let snapshot = battery.snapshot();
        assert_eq!(
            (snapshot.percent, snapshot.peripherals[0].percent, snapshot.charge_threshold),
            (60, Some(25), Some(initial_threshold))
        );

        super::super::dispatch(
            &battery,
            &envelope(shared::Capability::Battery, "enable_charge_threshold", vec![false.into()]),
        );
        while battery.snapshot().charge_threshold.is_some_and(|t| t.enabled) {
            within(changed.recv()).await.unwrap();
        }
        assert_eq!(battery.snapshot().charge_threshold, Some(ChargeThreshold { enabled: false, ..initial_threshold }));

        drop(first);
        while battery.snapshot().present {
            within(changed.recv()).await.unwrap();
        }
        let display = FakeDevice { kind: UPOWER_TYPE_BATTERY, percentage: 40.0, ..Default::default() };
        let _second = serve(&bus, Vec::new(), display, 50.0).await;
        while battery.snapshot().percent != 40 {
            within(changed.recv()).await.unwrap();
        }
        let snapshot = battery.snapshot();
        assert_eq!(
            (snapshot.present, snapshot.percent, snapshot.health, snapshot.charge_threshold),
            (true, 40, None, None)
        );
        assert!(
            !serde_json::to_value(&snapshot).unwrap().as_object().unwrap().contains_key("charge_threshold"),
            "no system battery serializes charge_threshold as absent"
        );

        let (events, mut changed) = mpsc::unbounded_channel();
        let (peripherals, updates) = mpsc::unbounded_channel();
        let connection = bus.connection().await;
        let state = Arc::new(Mutex::new(BatteryState::default()));
        let threshold_device = Arc::new(Mutex::new(None));
        let follower = tokio::spawn(super::super::peripherals::run(connection.clone(), peripherals));
        let controller = tokio::spawn(run_battery_task(connection, state, threshold_device, events, updates));
        within(changed.recv()).await.unwrap();
        drop(changed);
        within(controller).await.unwrap();
        within(follower).await.unwrap();
    }

    #[test]
    fn a_zero_on_mains_right_after_a_reading_keeps_the_reading() {
        let previous =
            BatteryState { present: true, percent: 70, state: BatteryStatus::PendingCharge, ..Default::default() };
        let glitch = BatteryState { percent: 0, ..previous.clone() };
        assert_eq!(hold_through_glitch(&previous, glitch).percent, 70);
        let drained = BatteryState { percent: 0, state: BatteryStatus::Discharging, ..previous.clone() };
        assert_eq!(hold_through_glitch(&previous, drained).percent, 0, "on battery a zero is a zero");
        assert!(
            !hold_through_glitch(&previous, BatteryState::default()).present,
            "a battery going away is not a glitch"
        );
    }

    #[test]
    fn get_all_reads_a_present_battery_and_ignores_a_non_battery_display_device() {
        let battery = properties(&[
            ("Type", 2u32.into()),
            ("IsPresent", true.into()),
            ("Percentage", 69.8f64.into()),
            ("State", 5u32.into()),
            ("TimeToEmpty", 0i64.into()),
            ("TimeToFull", 8040i64.into()),
        ]);
        assert_eq!(
            from_properties(&battery),
            BatteryState {
                present: true,
                percent: 70,
                state: BatteryStatus::PendingCharge,
                time_to_empty: None,
                time_to_full: Some(8040),
                ..BatteryState::default()
            }
        );
        let mains = properties(&[("Type", 1u32.into()), ("IsPresent", true.into()), ("Percentage", 50f64.into())]);
        assert_eq!(from_properties(&mains), BatteryState::default());
    }
}
