//! [`BrightnessController`] owns `mantle.brightness` and its write action.

pub use shared::state::brightness::BrightnessState;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::{debug, warn};
use tokio::sync::mpsc::UnboundedSender;

use super::super::logind::set_brightness;
use super::super::scale::{raw_from_percent, read_percent};
use super::super::{publish, read_attr, read_parsed, udev_watch};

/// Device preference from `Documentation/ABI/stable/sysfs-class-backlight`: firmware (0) <
/// platform (1) < raw (2), with unknown/missing last (3), not excluded.
fn device_type_rank(entry_dir: &Path) -> u8 {
    match read_attr(entry_dir, "type").as_deref() {
        Some("firmware") => 0,
        Some("platform") => 1,
        Some("raw") => 2,
        _ => 3,
    }
}

/// Picks one `max_brightness > 0` device (ADR-0053), ranked by [`device_type_rank`] and then
/// sorted directory name for deterministic boot-to-boot selection. `None` if none qualifies.
fn select_backlight_device(backlight_root: &Path) -> Option<(PathBuf, i32)> {
    std::fs::read_dir(backlight_root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter_map(|dir| {
            let max: i32 = read_parsed(&dir, "max_brightness").unwrap_or(0);
            (max > 0).then_some((dir, max))
        })
        .min_by(|(dir_a, _), (dir_b, _)| {
            device_type_rank(dir_a).cmp(&device_type_rank(dir_b)).then_with(|| dir_a.cmp(dir_b))
        })
}

/// The device [`select_backlight_device`] chose. Its `max_brightness` and sysfs directory do not
/// change while it exists.
struct BacklightDevice {
    dir: PathBuf,
    max: i32,
}

/// Cadence when the udev watch is unavailable.
const POLL_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct BrightnessController {
    state: Arc<Mutex<BrightnessState>>,
    device: Arc<Mutex<Option<BacklightDevice>>>,
    system_bus: zbus::Connection,
    pub(super) writes: super::super::LatestWrites,
}

impl super::super::Writer for BrightnessController {
    /// `brightness:set(pct)`. Logs and returns when this machine has no backlight device.
    async fn write(&self, pct: f64) {
        let Some((dir, max)) =
            self.device.lock().expect("mutex poisoned").as_ref().map(|device| (device.dir.clone(), device.max))
        else {
            debug!("set called but no backlight device was found; ignored");
            return;
        };
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        let raw = raw_from_percent(pct, max) as u32;
        // logind refuses SetBrightness from a non-active session (for example a background VT).
        // Log that error; do not retry it.
        if let Err(err) = set_brightness(&self.system_bus, "backlight", &name, raw).await {
            warn!("SetBrightness(backlight, {name}, {raw}) failed: {err}");
        }
    }
}

impl BrightnessController {
    /// `backlight_root` (default `/sys/class/backlight`) is injected for tests. `system_bus` is
    /// the Supervisor's existing connection used by [`set_brightness`]. Until a usable device
    /// exists nothing is published (see `brightness/mod.rs`); the watch picks up one added later.
    pub fn new(backlight_root: PathBuf, system_bus: zbus::Connection, events: UnboundedSender<()>) -> Self {
        let controller = Self { state: Arc::default(), device: Arc::default(), system_bus, writes: Default::default() };
        crate::task::spawn(run_brightness_task(backlight_root, controller.clone(), events));
        controller
    }

    pub fn snapshot(&self) -> BrightnessState {
        *self.state.lock().expect("brightness state mutex poisoned")
    }

    /// Selects the device again, for one added or removed since, and publishes its reading on
    /// change. No device, or one failing its read mid-removal, publishes nothing: `brightness` has
    /// no value meaning "gone", so the last reading stays. Returns false once the receiver is gone.
    fn refresh(&self, backlight_root: &Path, events: &UnboundedSender<()>) -> bool {
        let mut device = self.device.lock().expect("mutex poisoned");
        let Some((dir, max)) = select_backlight_device(backlight_root) else {
            *device = None;
            return !events.is_closed();
        };
        let Some(percent) = read_percent(&dir, max) else { return !events.is_closed() };
        let appeared = device.as_ref().is_none_or(|old| old.dir != dir);
        if appeared {
            *device = Some(BacklightDevice { dir, max });
        }
        drop(device);
        let next = BrightnessState { percent };
        if appeared {
            // A device's first reading is news even when it equals the default `0`.
            *self.state.lock().expect("brightness state mutex poisoned") = next;
            return events.send(()).is_ok();
        }
        publish(&self.state, events, next)
    }
}

/// Builds the udev watch first, so a device added during the first read is not missed. Then
/// publishes a changed reading after each udev event, or every [`POLL_INTERVAL`] without a watch.
async fn run_brightness_task(backlight_root: PathBuf, controller: BrightnessController, events: UnboundedSender<()>) {
    let watch = udev_watch(&["backlight"]);
    if !controller.refresh(&backlight_root, &events) {
        return;
    }
    let mut watch = watch
        .inspect_err(|err| {
            warn!("failed to set up the udev backlight watch ({err}); falling back to a {POLL_INTERVAL:?} poll")
        })
        .ok();
    loop {
        if let Some(live) = &mut watch {
            // `readable_mut`, not `readable`: only udev's `send` feature is enabled, not `sync`.
            let drained = live.readable_mut().await.map(|mut guard| {
                // Cleared before the drain, so an event landing during it re-arms the fd.
                guard.clear_ready();
                for _event in guard.get_inner().iter() {}
            });
            if let Err(err) = drained {
                warn!(
                    "the udev backlight watch's fd errored ({err}); falling back to a {POLL_INTERVAL:?} poll for the rest of this run"
                );
                watch = None;
                continue;
            }
        } else {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        if !controller.refresh(&backlight_root, &events) {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::capabilities::test_support::{dispatcher, p2p_pair, p2p_pair_serving, within};

    fn write_entry(root: &Path, name: &str, attrs: &[(&str, &str)]) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (attr, value) in attrs {
            std::fs::write(dir.join(attr), value).unwrap();
        }
    }

    #[test]
    fn select_backlight_device_prefers_firmware_over_platform_over_raw() {
        let root = tempfile::tempdir().unwrap();
        write_entry(root.path(), "acpi_video0", &[("type", "platform"), ("max_brightness", "100")]);
        write_entry(root.path(), "intel_backlight", &[("type", "raw"), ("max_brightness", "19200")]);
        write_entry(root.path(), "some_fw_backlight", &[("type", "firmware"), ("max_brightness", "255")]);

        let (dir, max) = select_backlight_device(root.path()).expect("expected a device to be selected");
        assert_eq!(dir, root.path().join("some_fw_backlight"));
        assert_eq!(max, 255);
    }

    /// logind's session object, forwarding each `SetBrightness`.
    struct Session(UnboundedSender<(String, String, u32)>);

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl Session {
        fn set_brightness(&self, subsystem: String, name: String, brightness: u32) {
            self.0.send((subsystem, name, brightness)).unwrap();
        }
    }

    /// A bus whose logind `session/auto` reports each `SetBrightness(subsystem, name, raw)` on the
    /// receiver, and the stub's own end, which must outlive the calls.
    pub(crate) async fn logind_session()
    -> (zbus::Connection, zbus::Connection, tokio::sync::mpsc::UnboundedReceiver<(String, String, u32)>) {
        let (calls, received) = tokio::sync::mpsc::unbounded_channel();
        let (bus, logind) =
            p2p_pair_serving(|peer| peer.serve_at("/org/freedesktop/login1/session/auto", Session(calls))).await;
        (bus, logind, received)
    }

    #[tokio::test]
    async fn dispatch_routes_set_to_logind_on_the_raw_scale_and_drops_the_rest() {
        let root = tempfile::tempdir().unwrap();
        write_entry(root.path(), "intel_backlight", &[("max_brightness", "200"), ("brightness", "100")]);
        let (bus, _logind, mut received) = logind_session().await;
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = BrightnessController::new(root.path().to_path_buf(), bus, events_tx);
        within(events_rx.recv()).await;
        let dispatch = dispatcher(shared::Capability::Brightness, super::super::dispatch, &controller);

        // `LatestWrites` keeps only the newest value, so each yield lets a wrongly started write take
        // its value before the next dispatch could replace it; that write would arrive first.
        for (action, arguments) in [("set", vec!["bright".into()]), ("set", vec![]), ("nonsense", vec![10.into()])] {
            dispatch(action, arguments);
            tokio::task::yield_now().await;
        }
        dispatch("set", vec![75.into()]);
        assert_eq!(within(received.recv()).await, Some(("backlight".into(), "intel_backlight".into(), 150)));
    }

    /// A dock or a hybrid GPU can add the backlight after startup; udev's `add` is what reselects.
    #[tokio::test]
    async fn a_backlight_added_later_is_picked_up_and_a_removed_one_keeps_its_reading() {
        let root = tempfile::tempdir().unwrap(); // empty -- the desktop case
        let (_service_side, caller_side) = p2p_pair().await;
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();

        let controller = BrightnessController::new(root.path().to_path_buf(), caller_side, events_tx.clone());
        let quiet = tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await;
        assert!(quiet.is_err(), "no device means no signal, not even the default state");

        write_entry(root.path(), "intel_backlight", &[("max_brightness", "19200"), ("brightness", "0")]);
        assert!(controller.refresh(root.path(), &events_tx));
        assert_eq!(events_rx.try_recv(), Ok(()), "a device's first reading pushes even at 0");

        std::fs::remove_dir_all(root.path().join("intel_backlight")).unwrap();
        write_entry(root.path(), "acpi_video0", &[("max_brightness", "200"), ("brightness", "80")]);
        assert!(controller.refresh(root.path(), &events_tx));
        assert_eq!((events_rx.try_recv(), controller.snapshot().percent), (Ok(()), 40));

        std::fs::remove_file(root.path().join("acpi_video0/brightness")).unwrap();
        assert!(controller.refresh(root.path(), &events_tx));
        assert!(events_rx.try_recv().is_err(), "a device failing its read mid-removal is not off");
        std::fs::remove_dir_all(root.path().join("acpi_video0")).unwrap();
        assert!(controller.refresh(root.path(), &events_tx));
        assert!(events_rx.try_recv().is_err(), "a removed backlight publishes nothing");
        assert_eq!(controller.snapshot().percent, 40);
        assert!(controller.device.lock().unwrap().is_none());
    }
}
