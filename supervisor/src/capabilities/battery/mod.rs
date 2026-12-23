//! `mantle.battery` reports the system battery through UPower's `DisplayDevice` and individual
//! peripheral batteries, health and charge thresholds through device enumeration. Its write action
//! is `battery:enable_charge_threshold(enabled)`.
//!
//! Not a `/sys/class/power_supply` udev watch: it misses capacity changes the kernel does not
//! announce and cannot tell a reached charge limit from running on battery (ADR-0080).

pub mod controller;
pub(crate) mod peripherals;

pub use controller::BatteryController;
use shared::action::BatteryAction;

/// `enable_charge_threshold` makes a UPower D-Bus call, so dispatch spawns it (ADR-0037, ADR-0029).
pub fn dispatch(controller: &BatteryController, envelope: &shared::CommandEnvelope) {
    let Some(action) = crate::parse_action::<BatteryAction>(&envelope.params) else { return };
    match action {
        BatteryAction::EnableChargeThreshold { enabled } => {
            let controller = controller.clone();
            crate::task::spawn(async move { controller.enable_charge_threshold(enabled).await });
        }
    }
}

#[cfg(test)]
pub(super) mod fixtures {
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::OwnedObjectPath;

    use crate::capabilities::test_support::PrivateBus;

    use super::controller::DISPLAY_DEVICE;

    pub(super) const MOUSE: &str = "/org/freedesktop/UPower/devices/mouse_test";
    pub(super) const SUPPLY: &str = "/org/freedesktop/UPower/devices/battery_BAT0";

    /// A system battery at 38.4 of its 42 Wh design (91% health) with a 75..80% charge threshold.
    struct FakeSupply {
        enabled: bool,
    }

    #[rustfmt::skip]
    #[zbus::interface(name = "org.freedesktop.UPower.Device")]
    impl FakeSupply {
        #[zbus(property, name = "Type")]
        fn kind(&self) -> u32 { 2 }
        #[zbus(property)]
        fn power_supply(&self) -> bool { true }
        #[zbus(property)]
        fn is_present(&self) -> bool { true }
        #[zbus(property)]
        fn energy_full(&self) -> f64 { 38.4 }
        #[zbus(property)]
        fn energy_full_design(&self) -> f64 { 42.0 }
        #[zbus(property)]
        fn charge_threshold_supported(&self) -> bool { true }
        #[zbus(property)]
        fn charge_threshold_enabled(&self) -> bool { self.enabled }
        #[zbus(property)]
        fn charge_start_threshold(&self) -> u32 { 75 }
        #[zbus(property)]
        fn charge_end_threshold(&self) -> u32 { 80 }
        async fn enable_charge_threshold(
            &mut self,
            enabled: bool,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> zbus::fdo::Result<()> {
            self.enabled = enabled;
            self.charge_threshold_enabled_changed(&emitter).await?;
            Ok(())
        }
    }

    #[derive(Default)]
    pub(super) struct FakeDevice {
        pub(super) kind: u32,
        pub(super) percentage: f64,
        pub(super) time_to_empty: i64,
        pub(super) time_to_full: i64,
    }

    #[rustfmt::skip]
    #[zbus::interface(name = "org.freedesktop.UPower.Device")]
    impl FakeDevice {
        #[zbus(property, name = "Type")]
        fn kind(&self) -> u32 { self.kind }
        #[zbus(property)]
        fn is_present(&self) -> bool { true }
        #[zbus(property)]
        pub(super) fn percentage(&self) -> f64 { self.percentage }
        #[zbus(property)]
        pub(super) fn time_to_empty(&self) -> i64 { self.time_to_empty }
        #[zbus(property)]
        pub(super) fn time_to_full(&self) -> i64 { self.time_to_full }
    }

    pub(super) struct FakeUPower {
        pub(super) paths: Vec<OwnedObjectPath>,
    }

    #[zbus::interface(name = "org.freedesktop.UPower")]
    impl FakeUPower {
        fn enumerate_devices(&self) -> Vec<OwnedObjectPath> {
            self.paths.clone()
        }
        #[zbus(signal)]
        pub(super) async fn device_added(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;
        #[zbus(signal)]
        pub(super) async fn device_removed(emitter: &SignalEmitter<'_>, device: OwnedObjectPath) -> zbus::Result<()>;
    }

    pub(super) async fn serve(
        bus: &PrivateBus,
        paths: Vec<OwnedObjectPath>,
        display: FakeDevice,
        mouse_percent: f64,
    ) -> zbus::Connection {
        bus.builder()
            .serve_at("/org/freedesktop/UPower", FakeUPower { paths })
            .unwrap()
            .serve_at(DISPLAY_DEVICE, display)
            .unwrap()
            .serve_at(MOUSE, FakeDevice { kind: 5, percentage: mouse_percent, ..Default::default() })
            .unwrap()
            .serve_at(SUPPLY, FakeSupply { enabled: true })
            .unwrap()
            .name("org.freedesktop.UPower")
            .unwrap()
            .build()
            .await
            .unwrap()
    }
}
