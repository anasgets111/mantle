//! [`SysinfoController`] runs configurable metric poll tasks feeding one `SysinfoState`.

pub use shared::state::sysinfo::SysinfoState;

use std::time::Duration;

use shared::action::SysinfoConfigure;
use shared::debug;

/// Owns the poll tasks and their state. Not `Clone`: synchronous, non-blocking `configure`
/// uses `&SysinfoController` directly.
pub struct SysinfoController {
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    /// cpu, ram, temp, disk, gpu, net and io.
    intervals: [tokio::sync::watch::Sender<Duration>; 7],
}

impl SysinfoController {
    /// Spawns dormant tasks (`Duration::ZERO`) until Lua calls `configure`. They share
    /// `signal_tx` and signal only after real-tick state updates. Temp inputs resolve on the first
    /// tick and again whenever a read fails.
    pub fn new(
        proc_root: std::path::PathBuf,
        hwmon_root: std::path::PathBuf,
        signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
    ) -> Self {
        let state = std::sync::Arc::new(std::sync::Mutex::new(SysinfoState::default()));

        let intervals = std::array::from_fn(|_| tokio::sync::watch::Sender::new(Duration::ZERO));
        let [cpu_rx, ram_rx, temp_rx, disk_rx, gpu_rx, net_rx, io_rx] = intervals.each_ref().map(|tx| tx.subscribe());

        crate::task::spawn(run_cpu_task(proc_root.clone(), cpu_rx, std::sync::Arc::clone(&state), signal_tx.clone()));
        crate::task::spawn(run_ram_task(proc_root.clone(), ram_rx, std::sync::Arc::clone(&state), signal_tx.clone()));
        crate::task::spawn(run_temp_task(
            hwmon_root.clone(),
            temp_rx,
            std::sync::Arc::clone(&state),
            signal_tx.clone(),
        ));
        crate::task::spawn(run_disk_task(disk_rx, std::sync::Arc::clone(&state), signal_tx.clone()));
        crate::task::spawn(run_gpu_task(hwmon_root, gpu_rx, std::sync::Arc::clone(&state), signal_tx.clone()));
        crate::task::spawn(run_net_task(proc_root.clone(), net_rx, std::sync::Arc::clone(&state), signal_tx.clone()));
        crate::task::spawn(run_io_task(proc_root, io_rx, std::sync::Arc::clone(&state), signal_tx));

        Self { state, intervals }
    }

    /// Applies parsed `sysinfo:configure(cfg)`: present intervals wake, retime, or suspend their
    /// task at `0`; absent ones stay unchanged. `send` errors only after task panic, logged here.
    pub fn configure(&self, cfg: SysinfoConfigure) {
        debug!(
            "configure: cpu={:?} ram={:?} temp={:?} disk={:?} gpu={:?} net={:?} io={:?}",
            cfg.cpu_interval,
            cfg.ram_interval,
            cfg.temp_interval,
            cfg.disk_interval,
            cfg.gpu_interval,
            cfg.net_interval,
            cfg.io_interval
        );
        let seconds = [
            cfg.cpu_interval,
            cfg.ram_interval,
            cfg.temp_interval,
            cfg.disk_interval,
            cfg.gpu_interval,
            cfg.net_interval,
            cfg.io_interval,
        ];
        for ((seconds, sender), name) in
            seconds.into_iter().zip(&self.intervals).zip(["cpu", "ram", "temp", "disk", "gpu", "net", "io"])
        {
            if let Some(sec) = seconds
                // Capped because tokio's `interval` adds it to an `Instant`, which aborts near `i64::MAX` seconds.
                && sender.send(Duration::from_secs(sec.min(u32::MAX.into()))).is_err()
            {
                debug!("{name} task is gone, {name}_interval update dropped");
            }
        }
    }

    /// Current combined state for `main.rs`'s signal-channel `select!` snapshot push.
    pub fn snapshot(&self) -> SysinfoState {
        self.state.lock().expect("sysinfo state mutex poisoned").clone()
    }
}

/// Writes one task's fields and publishes only if that changed something.
///
/// Every send hydrates a `StateSnapshot`, which marks the scene dirty and costs a whole re-resolve
/// (ADR-0044 decision 2). A machine at rest reports the same rounded percentage and the same whole
/// Celsius for minutes together, so an unconditional send would buy a re-resolve per tick for no
/// new information. The sample itself is still taken and still stored: `cpu_percent` needs the
/// counters for the next delta whether or not the rounded result moved.
fn publish_if_changed(
    state: &std::sync::Mutex<SysinfoState>,
    signal_tx: &tokio::sync::mpsc::UnboundedSender<()>,
    write: impl FnOnce(&mut SysinfoState) -> bool,
) {
    // Drop the lock before sending: the receiver hydrates a snapshot and must never wait on a
    // poll task's mutex to do it.
    let changed = {
        let mut state = state.lock().expect("sysinfo state mutex poisoned");
        write(&mut state)
    };
    if changed {
        let _ = signal_tx.send(());
    }
}

/// Stores `sample` and reports a change; a failed sample (`None`) keeps the last good value rather
/// than blanking it for a whole interval.
fn replace_if_sampled<T: PartialEq>(slot: &mut T, sample: Option<T>) -> bool {
    sample.is_some_and(|sample| std::mem::replace(slot, sample) != *slot)
}

/// One metric's poll loop: parked while its interval is zero, otherwise `tick(fresh)` at the next
/// wall-clock second and once per interval after. `fresh` marks the first tick after entry or a
/// dormant spell; the next one comes a full interval later, so a delta never spans a few ms.
async fn run_async_ticker<F, Fut>(mut interval_rx: tokio::sync::watch::Receiver<Duration>, mut tick: F)
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut fresh = true;
    loop {
        let interval = *interval_rx.borrow_and_update();
        if interval.is_zero() {
            // ADR-0035: no timer while parked; wake only on an interval change.
            fresh = true;
            if interval_rx.changed().await.is_err() {
                return; // every SysinfoController that could reconfigure this task is gone
            }
            continue;
        }
        // One sample on entry, not on every reconfigure: a reload would re-sample and blip cpu.
        let first = std::mem::take(&mut fresh);
        if first {
            tick(true).await;
        }
        // On the clock's second, so a whole-second interval lands in `clock`'s push turn.
        let second = crate::capabilities::clock::controller::next_wall_clock_second();
        let mut ticker = tokio::time::interval_at(if first { second + interval } else { second }, interval);
        loop {
            tokio::select! {
                _ = ticker.tick() => tick(false).await,
                changed = interval_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break; // interval reconfigured -- rebuild dormant/ticking in the outer loop
                }
            }
        }
    }
}

/// [`run_async_ticker`] for synchronous reads. `previous` is the tick's memory across samples,
/// cleared on a fresh tick: `/proc/stat` counters are cumulative since boot, so a delta across a
/// dormant spell is bogus.
async fn run_ticker<T>(interval_rx: tokio::sync::watch::Receiver<Duration>, mut tick: impl FnMut(&mut Option<T>)) {
    let mut previous = None;
    run_async_ticker(interval_rx, |fresh| {
        if fresh {
            previous = None;
        }
        tick(&mut previous);
        std::future::ready(())
    })
    .await
}

/// `cpu_percent` task. The first tick after cold start or resume stores only a sample.
async fn run_cpu_task(
    proc_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    run_ticker(interval_rx, |previous| match super::cpu::read_sample(&proc_root) {
        Ok(sample) => {
            if let Some(prev) = previous.take() {
                let percent = super::cpu::delta_percent(&prev, &sample);
                publish_if_changed(&state, &signal_tx, |state| {
                    replace_if_sampled(&mut state.cpu_percent, Some(percent))
                });
            }
            *previous = Some(sample);
        }
        Err(err) => debug!("failed to read /proc/stat: {err}"),
    })
    .await
}

/// `ram_percent`/`swap_percent` task. One `/proc/meminfo` read per tick; `swap_percent` rides
/// `ram_interval` with no separate interval (ADR-0035).
async fn run_ram_task(
    proc_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    run_ticker(interval_rx, |_: &mut Option<()>| match super::ram::read_meminfo(&proc_root) {
        Ok(info) => {
            let (ram_percent, swap_percent) = super::ram::compute_percentages(&info);
            publish_if_changed(&state, &signal_tx, |state| {
                replace_if_sampled(&mut state.ram_percent, Some(ram_percent))
                    | replace_if_sampled(&mut state.swap_percent, Some(swap_percent))
            });
        }
        Err(err) => debug!("failed to read /proc/meminfo: {err}"),
    })
    .await
}

/// `temp_cores`/`temp_gpu` task. Each tick reads the inputs resolved so far; `temp_gpu` rides
/// `temp_interval`.
async fn run_temp_task(
    hwmon_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    let (mut core_inputs, mut gpu_input) = ((None, Vec::new()), None);
    run_ticker(interval_rx, |_: &mut Option<()>| {
        let (temp_source, temp_cores) = super::temp::sample_temp_cores(&mut core_inputs, &hwmon_root);
        let temp_gpu = super::temp::sample_temp_gpu(&mut gpu_input, &hwmon_root);
        publish_if_changed(&state, &signal_tx, |state| {
            replace_if_sampled(&mut state.temp_cores, Some(temp_cores))
                | replace_if_sampled(&mut state.temp_source, Some(temp_source))
                | replace_if_sampled(&mut state.temp_gpu, Some(temp_gpu))
        });
    })
    .await
}

/// `disks` task. Each tick queries storage topology via `disk::read_disks`.
async fn run_disk_task(
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    run_async_ticker(interval_rx, |_| async {
        let mut disks = super::disk::read_disks().await;
        publish_if_changed(&state, &signal_tx, |state| {
            if let Some(disks) = &mut disks {
                super::disk::keep_io_rates(&state.disks, disks);
            }
            replace_if_sampled(&mut state.disks, disks)
        });
    })
    .await
}

/// `gpu` telemetry task. Each tick samples GPU load, VRAM, and temperature via `gpu::sample_gpu`.
async fn run_gpu_task(
    hwmon_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    let drm_root = hwmon_root.parent().unwrap_or(&hwmon_root).join("drm");
    let mut gpu_input = None;
    run_async_ticker(interval_rx, |_| {
        let temp_gpu = super::temp::sample_temp_gpu(&mut gpu_input, &hwmon_root);
        let (drm_root, state, signal_tx) = (&drm_root, &state, &signal_tx);
        async move {
            // ponytail: a failed sample keeps the last reading, so an unplugged eGPU stays; drop it after N misses.
            let gpu = super::gpu::sample_gpu(drm_root, temp_gpu).await;
            publish_if_changed(state, signal_tx, |state| replace_if_sampled(&mut state.gpu, gpu.map(Some)));
        }
    })
    .await
}

/// `net_rx_bytes_sec`/`net_tx_bytes_sec` task. The first tick stores a baseline sample; later ticks
/// compute bytes per second over elapsed monotonic time.
async fn run_net_task(
    proc_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    run_ticker(interval_rx, |previous: &mut Option<(super::net::NetSample, std::time::Instant)>| {
        match super::net::read_sample(&proc_root) {
            Ok(sample) => {
                let now = std::time::Instant::now();
                if let Some((prev_sample, prev_time)) = previous.take() {
                    let elapsed = (now - prev_time).as_secs_f64();
                    let (rx, tx) = super::net::delta_rate(&prev_sample, &sample, elapsed);
                    publish_if_changed(&state, &signal_tx, |state| {
                        replace_if_sampled(&mut state.net_rx_bytes_sec, Some(rx))
                            | replace_if_sampled(&mut state.net_tx_bytes_sec, Some(tx))
                    });
                }
                *previous = Some((sample, now));
            }
            Err(err) => debug!("failed to read /proc/net/dev: {err}"),
        }
    })
    .await
}

/// Per-disk I/O rate task, shaped like [`run_net_task`]. Only disks the `disks` task has listed
/// get rates, which keeps out zram, loop and dm devices and partitions.
async fn run_io_task(
    proc_root: std::path::PathBuf,
    interval_rx: tokio::sync::watch::Receiver<Duration>,
    state: std::sync::Arc<std::sync::Mutex<SysinfoState>>,
    signal_tx: tokio::sync::mpsc::UnboundedSender<()>,
) {
    run_ticker(interval_rx, |previous: &mut Option<(super::disk::IoSample, std::time::Instant)>| {
        match super::disk::read_io_sample(&proc_root) {
            Ok(sample) => {
                let now = std::time::Instant::now();
                if let Some((prev_sample, prev_time)) = previous.take() {
                    let elapsed = (now - prev_time).as_secs_f64();
                    publish_if_changed(&state, &signal_tx, |state| {
                        state.disks.iter_mut().fold(false, |changed, disk| {
                            let rates = super::disk::io_rates(&prev_sample, &sample, &disk.name, elapsed);
                            let old = (disk.read_bytes_sec, disk.write_bytes_sec, disk.busy_percent);
                            (disk.read_bytes_sec, disk.write_bytes_sec, disk.busy_percent) = rates;
                            changed | (old != rates)
                        })
                    });
                }
                *previous = Some((sample, now));
            }
            Err(err) => debug!("failed to read /proc/diskstats: {err}"),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::temp::tests::{write_chip, write_sensor};
    use crate::capabilities::test_support::{dispatcher, envelope};

    #[tokio::test(start_paused = true)]
    async fn the_first_sample_is_immediate_and_a_reconfigure_does_not_resample() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::watch::channel(std::time::Duration::from_secs(60));
        let seen = count.clone();
        tokio::spawn(super::run_ticker(rx, move |_: &mut Option<()>| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let samples = || count.load(std::sync::atomic::Ordering::SeqCst);
        tokio::task::yield_now().await;
        assert_eq!(samples(), 1);
        // The next sample waits a whole interval, so the first delta is not a few ms wide.
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert_eq!(samples(), 1);
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(samples(), 2);
        tx.send(std::time::Duration::from_secs(60)).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(samples(), 2);
    }

    #[test]
    fn dispatch_sets_each_present_interval_and_ignores_the_rest() {
        let channels: [_; 7] = std::array::from_fn(|_| tokio::sync::watch::channel(Duration::ZERO));
        let intervals = channels.each_ref().map(|(tx, _)| tx.clone());
        let controller = super::SysinfoController { state: Default::default(), intervals };
        let dispatch = dispatcher(shared::Capability::Sysinfo, super::super::dispatch, &controller);
        let intervals = || channels.each_ref().map(|(_, rx)| rx.borrow().as_secs());

        let all = serde_json::json!({
            "cpu_interval": 1, "ram_interval": 2, "temp_interval": 3,
            "disk_interval": 4, "gpu_interval": 5, "net_interval": 6, "io_interval": 7,
        });
        dispatch("configure", vec![all]);
        assert_eq!(intervals(), [1, 2, 3, 4, 5, 6, 7]);
        dispatch("configure", vec![serde_json::json!({ "cpu_interval": "often" })]);
        dispatch("configure", vec![]);
        dispatch("nonsense", vec![serde_json::json!({ "cpu_interval": 9 })]);
        dispatch("configure", vec![serde_json::json!({ "net_interval": 0 })]);
        assert_eq!(intervals(), [1, 2, 3, 4, 5, 0, 7], "an absent interval keeps the current one");
    }

    /// A controller over `root`'s `proc` and `hwmon`, polling only what `intervals` sets, and the
    /// receiver of its publishes.
    fn polling(
        root: &std::path::Path,
        intervals: serde_json::Value,
    ) -> (super::SysinfoController, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = super::SysinfoController::new(root.join("proc"), root.join("hwmon"), tx);
        super::super::dispatch(&controller, &envelope(shared::Capability::Sysinfo, "configure", vec![intervals]));
        (controller, rx)
    }

    /// The next publish, within two of the tests' 60 s intervals: the ticks sit on the wall clock's
    /// second, so the first can come up to one second late.
    async fn published(rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
        let next = tokio::time::timeout(Duration::from_secs(120), rx.recv()).await;
        assert_eq!(next, Ok(Some(())), "a tick that moved a field publishes");
    }

    /// Lets the first tick run, which takes its sample at once: the paused clock advances only once
    /// every task is idle, and the next tick is a whole interval away.
    async fn first_tick() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    fn write(path: std::path::PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    // Each sample below moves both of a task's fields, then only one: a publish that needed both,
    // or either but not both, fails one of the two.

    #[tokio::test(start_paused = true)]
    async fn the_cpu_task_publishes_the_busy_share_between_two_ticks() {
        let root = tempfile::tempdir().unwrap();
        let stat = root.path().join("proc/stat");
        write(stat.clone(), "cpu 100 0 0 900 0 0 0 0\n");
        let (controller, mut rx) = polling(root.path(), serde_json::json!({ "cpu_interval": 60 }));
        first_tick().await;
        write(stat, "cpu 400 0 0 1600 0 0 0 0\n"); // busy 300 of 1000
        published(&mut rx).await;
        assert_eq!(controller.snapshot().cpu_percent, 30);
    }

    #[tokio::test(start_paused = true)]
    async fn the_ram_task_publishes_ram_and_swap() {
        let root = tempfile::tempdir().unwrap();
        let meminfo = root.path().join("proc/meminfo");
        let fields = |available| {
            format!("MemTotal: 1000 kB\nMemAvailable: {available} kB\nSwapTotal: 1000 kB\nSwapFree: 750 kB\n")
        };
        write(meminfo.clone(), &fields(500));
        let (controller, mut rx) = polling(root.path(), serde_json::json!({ "ram_interval": 60 }));
        published(&mut rx).await;
        let percents = |state: shared::state::sysinfo::SysinfoState| (state.ram_percent, state.swap_percent);
        assert_eq!(percents(controller.snapshot()), (50, 25));
        write(meminfo, &fields(250));
        published(&mut rx).await;
        assert_eq!(percents(controller.snapshot()), (75, 25));
    }

    #[tokio::test(start_paused = true)]
    async fn the_temp_task_publishes_core_and_gpu_temperatures() {
        let root = tempfile::tempdir().unwrap();
        let hwmon = root.path().join("hwmon");
        write_chip(&hwmon, "hwmon1", "amdgpu");
        write_sensor(&hwmon.join("hwmon1"), 1, "edge", 51_000);
        let (controller, mut rx) = polling(root.path(), serde_json::json!({ "temp_interval": 60 }));
        published(&mut rx).await;
        let temps = |state: shared::state::sysinfo::SysinfoState| (state.temp_cores, state.temp_source, state.temp_gpu);
        assert_eq!(temps(controller.snapshot()), (vec![], None, Some(51)));
        // A late-loading CPU chip changes `temp_cores` and `temp_source` together, `temp_gpu` not.
        let core = Some(shared::state::sysinfo::TempSource::Core);
        write_chip(&hwmon, "hwmon0", "coretemp");
        write_sensor(&hwmon.join("hwmon0"), 2, "Core 0", 40_000);
        published(&mut rx).await;
        assert_eq!(temps(controller.snapshot()), (vec![40], core, Some(51)));
        write_sensor(&hwmon.join("hwmon0"), 2, "Core 0", 45_000);
        published(&mut rx).await;
        assert_eq!(temps(controller.snapshot()), (vec![45], core, Some(51)));
    }

    /// Rates divide by real elapsed time, which the paused clock does not hold still, so only
    /// zero against non-zero is asserted.
    #[tokio::test(start_paused = true)]
    async fn the_net_task_publishes_receive_and_transmit_rates() {
        let root = tempfile::tempdir().unwrap();
        let dev = root.path().join("proc/net/dev");
        let counters = |rx: u64, tx: u64| format!("eth0: {rx} 0 0 0 0 0 0 0 {tx} 0 0 0 0 0 0 0\n");
        write(dev.clone(), &counters(100, 100));
        let (controller, mut rx) = polling(root.path(), serde_json::json!({ "net_interval": 60 }));
        first_tick().await;
        let moving =
            |state: shared::state::sysinfo::SysinfoState| (state.net_rx_bytes_sec > 0, state.net_tx_bytes_sec > 0);
        for (received, sent, expected) in
            [(200, 200, (true, true)), (200, 200, (false, false)), (300, 200, (true, false))]
        {
            write(dev.clone(), &counters(received, sent));
            published(&mut rx).await;
            assert_eq!(moving(controller.snapshot()), expected, "{received} received, {sent} sent");
        }
    }

    /// Only a disk `lsblk` listed gets rates; a partition or zram line in `/proc/diskstats` adds none.
    /// Both disks move in the same tick, so one disk's change cannot cancel the other's.
    #[tokio::test(start_paused = true)]
    async fn the_io_task_fills_rates_on_listed_disks_only() {
        let root = tempfile::tempdir().unwrap();
        let stats = root.path().join("proc/diskstats");
        let counters = |read: u64, written: u64| {
            ["sda", "sda1", "sdb", "zram0"]
                .map(|name| format!("8 0 {name} 0 0 {read} 0 0 0 {written} 0 0 0 0\n"))
                .concat()
        };
        write(stats.clone(), &counters(0, 0));
        let (controller, mut rx) = polling(root.path(), serde_json::json!({ "io_interval": 60 }));
        let mut disk = crate::capabilities::sysinfo::disk::parse_lsblk(
            r#"{"blockdevices":[{"name":"sda","type":"disk","mountpoints":["/"],"fsused":1,"fssize":2},
                {"name":"sdb","type":"disk","mountpoints":["/home"],"fsused":1,"fssize":2}]}"#,
        )
        .unwrap();
        controller.state.lock().unwrap().disks.append(&mut disk);
        first_tick().await;
        let moving = |state: shared::state::sysinfo::SysinfoState| {
            state.disks.iter().map(|d| (d.read_bytes_sec > 0, d.write_bytes_sec > 0)).collect::<Vec<_>>()
        };
        for (read, written, expected) in [(8, 8, (true, true)), (8, 8, (false, false)), (16, 8, (true, false))] {
            write(stats.clone(), &counters(read, written));
            published(&mut rx).await;
            assert_eq!(moving(controller.snapshot()), [expected; 2], "{read} {written}");
        }
    }
}
