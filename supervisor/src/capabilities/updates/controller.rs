//! [`UpdatesController`]: `mantle.updates` write-action dispatcher and state owner (ADR-0034).

pub use shared::state::updates::UpdatesState;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use shared::{debug, warn};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::time::Instant;

use super::backend::Backend;
use super::install::{Follower, run_install};
use super::reboot::{REBOOT_MARKER, run_reboot_marker_task};
use crate::capabilities::{epoch_seconds, replace, update};
use shared::action::UpdatesConfigure;
#[cfg(test)]
use shared::state::updates::UpdateCandidate;
/// How often a scheduled check asks whether it is due; also the first retry delay after a failure,
/// doubled per further consecutive failure up to the interval.
const CHECK_POLL: Duration = Duration::from_secs(300);

/// Cloneable so `dispatch` can hand an `Arc`-backed copy to the spawned install task.
#[derive(Clone)]
pub struct UpdatesController {
    /// Package manager backend, or `None`; actions then no-op instead of failing a check.
    backend: Option<Arc<dyn Backend>>,
    state: Arc<Mutex<UpdatesState>>,
    interval_tx: watch::Sender<Duration>,
    /// `updates:check` nudge. Capacity one plus `try_send` collapses a burst into one check.
    check_now_tx: tokio::sync::mpsc::Sender<()>,
    events: UnboundedSender<()>,
    /// The install log every shell of the user shares; the error is why there is none.
    install_log: Result<PathBuf, String>,
}

impl UpdatesController {
    /// Detects the package manager and starts a dormant scheduler (`Duration::ZERO`) until
    /// `updates:configure`. Pushes immediately so `package_manager` can decide indicator presence,
    /// including on machines with no backend and no later scheduler event. This makes the indicator
    /// appear at login rather than after the first check.
    pub fn new(events: UnboundedSender<()>) -> Self {
        let install_log = shared::runtime_root().map(|root| root.join("install.log")).map_err(|err| err.to_string());
        Self::with_backend(super::backend::detect().map(Arc::from), PathBuf::from(REBOOT_MARKER), install_log, events)
    }

    /// [`UpdatesController::new`] with a caller-supplied backend, marker path and install log for tests.
    /// The marker is a parameter because a real `/run` marker, written by any pacman run on the machine
    /// running the suite, otherwise pushes an extra `Changed` into every scheduler test.
    pub(super) fn with_backend(
        backend: Option<Arc<dyn Backend>>,
        reboot_marker: PathBuf,
        install_log: Result<PathBuf, String>,
        events: UnboundedSender<()>,
    ) -> Self {
        let state = Arc::new(Mutex::new(UpdatesState {
            package_manager: backend.as_ref().map(|backend| backend.name().to_string()),
            aur_helper: backend.as_ref().and_then(|backend| backend.aur_helper()).map(String::from),
            ..UpdatesState::default()
        }));
        let (interval_tx, interval_rx) = watch::channel(Duration::ZERO);
        let (check_now_tx, check_now_rx) = tokio::sync::mpsc::channel(1);
        if let Some(backend) = backend.clone() {
            crate::task::spawn(run_check_task(backend, interval_rx, check_now_rx, Arc::clone(&state), events.clone()));
            crate::task::spawn(run_reboot_marker_task(reboot_marker, Arc::clone(&state), events.clone()));
        }
        // The last install, which an earlier shell may have started. Read here, so the first push already
        // holds it and no `install()` can come before it.
        if let Some(backend) = backend.clone()
            && let Some(mut follower) = install_log.as_ref().ok().and_then(|log| Follower::open(log).ok())
            && follower.step(&*backend, &state, &events)
        {
            crate::task::spawn(follower.follow(backend, Arc::clone(&state), events.clone()));
        }
        let _ = events.send(());
        Self { backend, state, interval_tx, check_now_tx, events, install_log }
    }

    /// Sets the schedule and optionally seeds a remembered check time (ADR-0113 amendment). Uses
    /// the seed only before this process checks, never moving `last_successful_check` backwards.
    /// Seeding pushes because the field is Lua-visible.
    pub fn configure(&self, configure: UpdatesConfigure) {
        let Some(backend) = &self.backend else { return };
        debug!("configure: interval_secs={}", configure.interval_secs);
        let aur_error = backend.set_aur(configure.aur);
        update(&self.state, &self.events, |state| {
            // With a helper there is nothing new to say: the last check's error stands until the next.
            let mut changed = (aur_error.is_some() || !configure.aur) && replace(&mut state.aur_error, aur_error);
            if let Some(checked_at) = configure.checked_at
                && state.last_successful_check.is_none()
            {
                state.last_successful_check = Some(checked_at);
                state.packages = configure.packages;
                changed = true;
            }
            changed
        });
        // Capped because tokio's `interval` adds it to an `Instant`, which aborts near `i64::MAX` seconds.
        if self.interval_tx.send(Duration::from_secs(configure.interval_secs.min(u32::MAX.into()))).is_err() {
            warn!("configure called but the check task is gone; ignored");
        }
    }

    /// `updates:check()`: runs one check regardless of schedule, including dormant mode. Refuses a
    /// second request while checking; the in-flight answer is the requested answer.
    pub fn check_now(&self) {
        if self.backend.is_none() {
            debug!("check() called on a machine with no package manager this Supervisor speaks; ignored");
            return;
        }
        if self.state.lock().expect("mutex poisoned").checking {
            debug!("check() called while a check is already running; ignored");
            return;
        }
        if self.check_now_tx.try_send(()).is_err() {
            debug!("check() could not be queued (one is already pending, or the check task is gone); ignored");
        }
    }

    /// `updates:install()`. Logged no-op without a backend or during another install; package
    /// managers share one database lock. The check-and-set is one critical section, so concurrent
    /// calls cannot both observe `installing == false` and launch upgrades.
    pub async fn install(&self) {
        let Some(backend) = self.backend.clone() else {
            debug!("install() called on a machine with no package manager this Supervisor speaks; ignored");
            return;
        };
        {
            let mut guard = self.state.lock().expect("mutex poisoned");
            if guard.installing {
                drop(guard);
                debug!("install() called while an install is already running; ignored");
                return;
            }
            guard.installing = true;
            guard.install_current_step = 0;
            guard.install_total_steps = 0;
            guard.install_current_package = String::new();
            guard.install_error = None;
            guard.install_started_at = None;
            guard.install_exit_code = None;
            guard.install_finished_at = None;
            guard.install_log.clear();
        }
        let _ = self.events.send(());
        run_install(backend, Arc::clone(&self.state), self.events.clone(), self.install_log.clone()).await;
    }

    /// The state under its lock: a push serializes it in place instead of cloning it.
    pub fn snapshot(&self) -> MutexGuard<'_, UpdatesState> {
        self.state.lock().expect("mutex poisoned")
    }
}

/// Runs until every `UpdatesController` (and its `Clone`s) drops. Spawned only with a backend. Each
/// check uses `tokio::task::spawn_blocking`: `Backend::check` waits on blocking subprocesses.
async fn run_check_task(
    backend: Arc<dyn Backend>,
    mut interval_rx: watch::Receiver<Duration>,
    mut check_now_rx: tokio::sync::mpsc::Receiver<()>,
    state: Arc<Mutex<UpdatesState>>,
    events: UnboundedSender<()>,
) {
    loop {
        let interval = *interval_rx.borrow_and_update();
        // `next` is an interval after the last start on tokio's clock, which stops in suspend, so
        // asking the wall clock every `CHECK_POLL` catches an overdue check and retries a failed
        // one. A config reload within the interval does not check again (ADR-0113 amendment).
        let wall = || {
            let last = state.lock().expect("mutex poisoned").last_successful_check;
            until_due(last, epoch_seconds(SystemTime::now()), interval)
        };
        // Backs off only while a check is due, so a failed manual check beside a recent good one
        // keeps the overdue poll. Offline with a daily interval, that is 9 checks a day, not 288.
        let poll = || {
            let failures = state.lock().expect("mutex poisoned").consecutive_check_failures;
            let backoff = CHECK_POLL.saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)));
            if wall().is_zero() { backoff.min(interval) } else { CHECK_POLL }
        };
        let mut next = Instant::now() + wall();
        loop {
            tokio::select! {
                // Dormant (`interval` 0) still answers `check_now`; a config may use a button
                // without a timer.
                _ = tokio::time::sleep_until(next.min(Instant::now() + poll())), if !interval.is_zero() => {
                    if Instant::now() >= next || wall().is_zero() {
                        next = Instant::now() + interval;
                        run_one_check(&backend, &state, &events).await;
                    }
                }
                asked = check_now_rx.recv() => {
                    if asked.is_none() {
                        return;
                    }
                    next = Instant::now() + interval;
                    run_one_check(&backend, &state, &events).await;
                }
                changed = interval_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break; // interval reconfigured; rebuild the schedule
                }
            }
        }
    }
}

/// Runs one scheduled or manual check. Pushes when `checking` rises and when the result is written,
/// so the state is visible during the sync. Failures preserve `packages` and write
/// only `check_error`.
async fn run_one_check(backend: &Arc<dyn Backend>, state: &Arc<Mutex<UpdatesState>>, events: &UnboundedSender<()>) {
    state.lock().expect("mutex poisoned").checking = true;
    let _ = events.send(());
    let started = epoch_seconds(SystemTime::now());

    // No timeout: every command a check runs has its own limit, and a check given up on would
    // still be running beside the next, sharing its download files.
    let backend = Arc::clone(backend);
    let result = tokio::task::spawn_blocking(move || backend.check())
        .await
        .map_err(|join_err| format!("check task panicked: {join_err}"));

    let mut guard = state.lock().expect("mutex poisoned");
    guard.checking = false;
    match result {
        Ok(Ok(report)) => {
            guard.packages = report.packages;
            guard.aur_error = report.aur_error;
            guard.last_successful_check = Some(started);
            guard.check_error = None;
            guard.consecutive_check_failures = 0;
        }
        Ok(Err(err)) | Err(err) => {
            guard.check_error = Some(err);
            guard.consecutive_check_failures = guard.consecutive_check_failures.saturating_add(1);
        }
    }
    drop(guard);
    let _ = events.send(());
}

/// Wall-clock time until a check is due: none with no successful check, once the last is
/// `interval` old, or when its stamp is in the future (a clock stepped back; the check rewrites it).
fn until_due(last_successful_check: Option<i64>, now: i64, interval: Duration) -> Duration {
    let Some(age) = last_successful_check.map(|last| now.saturating_sub(last)) else { return Duration::ZERO };
    u64::try_from(age).map_or(Duration::ZERO, |age| interval.saturating_sub(Duration::from_secs(age)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::capabilities::test_support::{dispatcher, poll_until, within};
    use crate::capabilities::updates::backend::{CheckReport, InstallCommand, InstallStep};

    /// A backend whose check always fails, with no network.
    pub(crate) const STUB: Checks<fn() -> Result<CheckReport, String>> =
        Checks(|| Err("this stub cannot check anything".to_string()));

    /// A backend whose check is the closure.
    pub(crate) struct Checks<F>(F);

    impl<F: Fn() -> Result<CheckReport, String> + Send + Sync + 'static> Backend for Checks<F> {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn check(&self) -> Result<CheckReport, String> {
            self.0()
        }
        fn install_command(&self) -> InstallCommand {
            InstallCommand { program: "true".to_string(), arguments: Vec::new() }
        }
        fn parse_install_step(&self, _: &mut InstallStep, _: &str) -> bool {
            false
        }
    }

    fn candidate() -> UpdateCandidate {
        UpdateCandidate {
            name: "linux".into(),
            old_version: "6.1".into(),
            new_version: "6.2".into(),
            download_size: 42,
            repository: "core".into(),
        }
    }

    #[tokio::test]
    async fn a_remembered_check_seeds_an_empty_slot_with_its_list_and_never_overwrites_a_real_one() {
        let (controller, mut events_rx) = failing_controller().await;

        // Without a time the list has no age and is dropped, so a badge cannot light up from a
        // list nobody can call fresh.
        controller.configure(UpdatesConfigure {
            interval_secs: 0,
            checked_at: None,
            packages: vec![candidate()],
            aur: false,
        });
        assert!(controller.snapshot().packages.is_empty());

        controller.configure(UpdatesConfigure {
            interval_secs: 0,
            checked_at: Some(1_800_000_000),
            packages: vec![candidate()],
            aur: false,
        });
        let seeded = controller.snapshot().clone();
        assert_eq!(seeded.last_successful_check, Some(1_800_000_000));
        assert_eq!(seeded.packages, vec![candidate()]);
        assert_eq!(events_rx.recv().await, Some(()), "a seed is Lua-visible, so it pushes");

        // A second seed is a later config reload, not a later check: the slot is taken.
        controller.configure(UpdatesConfigure {
            interval_secs: 0,
            checked_at: Some(1_700_000_000),
            packages: vec![],
            aur: false,
        });
        let kept = controller.snapshot().clone();
        assert_eq!(
            kept.last_successful_check,
            Some(1_800_000_000),
            "this must never move the last-check time backwards"
        );
        assert_eq!(kept.packages, vec![candidate()]);
    }

    /// The construction push is consumed here, so each test's own assertions start from the first
    /// signal it actually caused.
    async fn failing_controller() -> (UpdatesController, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller =
            UpdatesController::with_backend(Some(Arc::new(STUB)), PathBuf::new(), Ok(PathBuf::new()), events_tx);
        assert_eq!(events_rx.recv().await, Some(()), "construction pushes the backend's name");
        (controller, events_rx)
    }

    /// The two pushes one check makes: `checking` up, then the answer.
    async fn await_one_check(events_rx: &mut tokio::sync::mpsc::UnboundedReceiver<()>) {
        for _ in 0..2 {
            events_rx.recv().await.expect("the check task must push at both edges of a check");
        }
    }

    #[tokio::test]
    async fn failed_checks_count_up_and_leave_the_last_good_answer_alone() {
        let (controller, mut events_rx) = failing_controller().await;
        let fresh = controller.snapshot().clone();
        assert_eq!(fresh.package_manager.as_deref(), Some("stub"));
        assert!(fresh.packages.is_empty());
        assert_eq!(fresh.last_successful_check, None, "naming the manager is not a check");
        // A count from an earlier good check, which a failure must not blank.
        controller.state.lock().unwrap().packages = vec![candidate(); 3];

        // Dormant mode answers `check_now`; a config may use a button without a timer.
        controller.check_now();
        await_one_check(&mut events_rx).await;
        let snapshot = controller.snapshot().clone();
        assert!(!snapshot.checking, "checking must fall again once the answer is written");
        assert!(snapshot.check_error.is_some());
        assert_eq!(snapshot.consecutive_check_failures, 1);
        assert_eq!(snapshot.last_successful_check, None);

        controller.check_now();
        await_one_check(&mut events_rx).await;

        let snapshot = controller.snapshot().clone();
        assert_eq!(snapshot.consecutive_check_failures, 2);
        assert_eq!(snapshot.packages.len(), 3, "a failed check reports the failure, it does not clear the list");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_scheduled_check_retries_within_minutes_then_backs_off_to_the_interval() {
        // Fails while `failing` is set.
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = failing.clone();
        let backend = Checks(move || match flag.load(std::sync::atomic::Ordering::SeqCst) {
            true => STUB.check(),
            false => Ok(CheckReport { packages: vec![], aur_error: None }),
        });
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller =
            UpdatesController::with_backend(Some(Arc::new(backend)), PathBuf::new(), Ok(PathBuf::new()), events_tx);
        assert_eq!(events_rx.try_recv().ok(), Some(()), "construction pushes");
        controller.configure(UpdatesConfigure { interval_secs: 1500, checked_at: None, packages: vec![], aur: false });
        let mut starts = Vec::new();
        for round in 0..9 {
            tokio::time::timeout(Duration::from_secs(1501), await_one_check(&mut events_rx))
                .await
                .expect("the next retry never started");
            starts.push(tokio::time::Instant::now());
            // Round 6 succeeds. Its stamp is then aged by an interval, as paused time cannot age the
            // wall clock, so the failures after it are due at once.
            failing.store(round != 5, std::sync::atomic::Ordering::SeqCst);
            if round == 6 {
                controller.state.lock().unwrap().last_successful_check = Some(epoch_seconds(SystemTime::now()) - 1500);
            }
        }
        let gaps: Vec<_> = starts.windows(2).map(|pair| (pair[1] - pair[0]).as_secs()).collect();
        // The first retry stays at 5 minutes: a failure at login, before the network is up. A
        // success starts the backoff over.
        assert_eq!(gaps, [300, 600, 1200, 1500, 1500, 1500, 300, 300]);
        assert_eq!(controller.snapshot().consecutive_check_failures, 2);
    }

    #[tokio::test]
    async fn a_reload_keeps_the_last_checks_aur_error_until_aur_is_off() {
        let failed = || Some("aur.archlinux.org is down".to_string());
        let backend = Checks(move || Ok(CheckReport { packages: vec![], aur_error: failed() }));
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller =
            UpdatesController::with_backend(Some(Arc::new(backend)), PathBuf::new(), Ok(PathBuf::new()), events_tx);
        assert_eq!(events_rx.try_recv().ok(), Some(()), "construction pushes");
        controller.check_now();
        within(await_one_check(&mut events_rx)).await;
        for (aur, expected) in [(true, failed()), (false, None)] {
            controller.configure(UpdatesConfigure { interval_secs: 0, checked_at: None, packages: vec![], aur });
            assert_eq!(controller.snapshot().aur_error, expected, "aur = {aur}");
        }
    }

    #[test]
    fn a_check_is_due_by_the_age_of_the_last_stamp() {
        let last = 1_800_000_000;
        let hour = Duration::from_secs(3600);
        // (last stamp, now, wait). A reload re-invokes `configure` on a controller that outlives the
        // generation, so a reconfigure within the interval must not sync again.
        for (stamp, now, wait, case) in [
            (None, last, 0, "the first check of a process is due at once"),
            (Some(last), last + 60, 3540, "a reconfigure within the interval waits out the rest"),
            (Some(last), last + 3600, 0, "exactly one interval old is due"),
            (Some(last), last + 7200, 0, "older than the interval"),
            // A clock stepped backwards leaves a stamp ahead of `now`. Reading it as recent would
            // stall checks until the clock catches up, across restarts since `checked_at` persists.
            (Some(last), last - 5000, 0, "a stamp in the future is due, and the check rewrites it"),
            (Some(i64::MAX), i64::MIN, 0, "and the subtraction cannot overflow"),
        ] {
            assert_eq!(until_due(stamp, now, hour), Duration::from_secs(wait), "{case}");
        }
    }

    #[tokio::test]
    async fn a_machine_with_no_package_manager_says_so_once_and_then_refuses_every_action() {
        // The whole point of the field: an indicator asks `package_manager` whether it belongs on
        // the bar, and on a machine with no manager nothing else would ever push to tell it.
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = UpdatesController::with_backend(None, PathBuf::new(), Ok(PathBuf::new()), events_tx);

        assert_eq!(events_rx.recv().await, Some(()));
        assert_eq!(controller.snapshot().package_manager, None);

        controller.configure(UpdatesConfigure {
            interval_secs: 3600,
            checked_at: Some(1_800_000_000),
            packages: vec![],
            aur: false,
        });
        controller.check_now();
        controller.install().await;

        assert_eq!(
            *controller.snapshot(),
            UpdatesState::default(),
            "no action may write state on a machine there is no manager to act with"
        );
        assert_eq!(events_rx.try_recv().ok(), None, "and none of them may push");
    }

    /// Records that an install asked for its command, then unwinds out of the spawned install task,
    /// so the test sees the install start without `run_install` writing a log or spawning anything.
    /// Its `aur_helper` is `Some` so the test also sees `with_backend` copy the helper into the state.
    struct Asked(std::sync::atomic::AtomicBool);

    impl Backend for Asked {
        fn name(&self) -> &'static str {
            "asked"
        }
        fn check(&self) -> Result<CheckReport, String> {
            STUB.check()
        }
        fn install_command(&self) -> InstallCommand {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            std::panic::resume_unwind(Box::new("stopped before the install log"))
        }
        fn parse_install_step(&self, _: &mut InstallStep, _: &str) -> bool {
            false
        }
        fn aur_helper(&self) -> Option<&'static str> {
            Some("paru")
        }
    }

    #[tokio::test]
    async fn dispatch_routes_check_configure_and_install() {
        let backend = Arc::new(Asked(Default::default()));
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller =
            UpdatesController::with_backend(Some(backend.clone()), PathBuf::new(), Ok(PathBuf::new()), events_tx);
        assert_eq!(events_rx.try_recv().ok(), Some(()), "construction pushes");
        assert_eq!(controller.snapshot().aur_helper.as_deref(), Some("paru"));
        let dispatch = dispatcher(shared::Capability::Updates, super::super::dispatch, &controller);

        dispatch("check", vec![]);
        within(await_one_check(&mut events_rx)).await;
        assert_eq!(controller.snapshot().consecutive_check_failures, 1);

        // Saved by an older Mantle: a field since removed is ignored.
        let mut saved = serde_json::to_value(candidate()).unwrap();
        saved["installed_size"] = 1.into();
        dispatch(
            "configure",
            vec![serde_json::json!({ "interval": 0, "checked_at": 1_800_000_000, "packages": [saved] })],
        );
        assert_eq!(controller.snapshot().packages.len(), 1);
        assert_eq!(controller.snapshot().last_successful_check, Some(1_800_000_000));
        assert_eq!(events_rx.try_recv().ok(), Some(()), "the seed pushes");

        controller.state.lock().unwrap().install_exit_code = Some(1);
        dispatch("install", vec![]);
        poll_until(|| backend.0.load(std::sync::atomic::Ordering::SeqCst).then_some(())).await;
        let snapshot = controller.snapshot().clone();
        assert!(snapshot.installing);
        assert_eq!(snapshot.install_exit_code, None, "a new install clears the last one's result");
        assert_eq!(events_rx.try_recv().ok(), Some(()), "and pushes before it runs");
    }
}
