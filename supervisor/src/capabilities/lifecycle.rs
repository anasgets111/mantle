use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use shared::{Capability, CommandEnvelope, debug};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::watch;

use super::android_connect::{self, AndroidConnectController};
use super::appearance::AppearanceController;
use super::applications::{self, ApplicationsController};
use super::audio::{self, mixer::PrivacySources};
use super::battery::{self, BatteryController};
use super::bluetooth::{self, BluetoothController};
use super::brightness::{self, BrightnessController};
use super::clock::{self, ClockController};
use super::folders::{self, FoldersController};
use super::idle::{self, IdleController};
use super::keyboard::{self, KeyboardController};
use super::mpris::{self, MprisController};
use super::network::{self, NetworkController};
use super::notifications::{self, NotificationsController};
use super::outputs::{self, OutputsController};
use super::power::{self, PowerController};
use super::privacy::{DirectCapture, PrivacyController};
use super::processes::{self, ProcessesController};
use super::radio::{self, RadioController};
use super::secrets::SecretsController;
use super::session_bus;
use super::signals::{Senders, Signal, Signals};
use super::storage::{self, StorageController};
use super::sysinfo::{self, SysinfoController};
use super::tray::{self, TrayController};
use super::updates::{self, UpdatesController};
use super::windows::{self, WindowsController};
use super::worker::{Worker, queue, spawn_worker};
use super::workspaces::{self, WorkspacesController};
use crate::compositor::{CompositorKind, ReloadBell, Sinks};
use crate::snapshot::push_snapshot;
use crate::{log_unstarted, socket};

/// On-demand controllers and their inputs. `audio` starts the PipeWire mixer and stores its command
/// channel; `lock` is boot-built in `main.rs` for relock (ADR-0060), and the Supervisor answers it.
pub struct Capabilities {
    android_connect: Option<AndroidConnectController>,
    network: Option<Worker<NetworkController>>,
    bluetooth: Option<Worker<BluetoothController>>,
    tray: Option<TrayController>,
    notifications: Option<NotificationsController>,
    mpris: Option<MprisController>,
    sysinfo: Option<SysinfoController>,
    keyboard: Option<Worker<KeyboardController>>,
    privacy: Option<PrivacyController>,
    appearance: Option<AppearanceController>,
    updates: Option<UpdatesController>,
    battery: Option<BatteryController>,
    brightness: Option<BrightnessController>,
    radio: Option<RadioController>,
    workspaces: Option<WorkspacesController>,
    windows: Option<WindowsController>,
    outputs: Option<OutputsController>,
    power: Option<PowerController>,
    clock: Option<ClockController>,
    applications: Option<ApplicationsController>,
    folders: Option<FoldersController>,
    storage: Option<StorageController>,
    secrets: Option<SecretsController>,
    processes: Option<ProcessesController>,
    audio: Option<audio::Audio>,
    idle: Option<IdleController>,

    senders: Senders,
    /// Event-shaped, not a roster entry: never pushes a `StateSnapshot`; events go to `main.rs`
    /// (ADR-0032).
    idle_tx: UnboundedSender<shared::IdleEvent>,
    /// Shared Supervisor system bus (ADR-0034); session-bus capabilities open their own.
    connection: zbus::Connection,
    sound_tx: std::sync::mpsc::SyncSender<PathBuf>,
    /// Mixer privacy channel (ADR-0034, ADR-0137). `audio` or `privacy` may start the mixer first
    /// and it publishes either way, so a queue here would retain every snapshot for a config that
    /// draws volume and no privacy indicator. A watch keeps only the latest, which is all
    /// `run_privacy_task` ever reads.
    privacy_tx: Option<watch::Sender<PrivacySources>>,
    privacy_sources: watch::Receiver<PrivacySources>,
    /// `workspaces`, `windows`, `keyboard`, `outputs` and, on niri, `privacy`'s shared compositor reader: whichever starts first
    /// spawns it, the others attach instead of opening another connection.
    compositor_reader: CompositorReader,
}

/// The state handles always exist; only the reader thread is deferred to first use.
struct CompositorReader {
    workspaces: Arc<Mutex<workspaces::controller::WorkspacesState>>,
    windows: Arc<Mutex<windows::controller::WindowsState>>,
    keyboard: keyboard::controller::LayoutSink,
    reloads: ReloadBell,
    captures: watch::Sender<Vec<DirectCapture>>,
    compositor: std::cell::OnceCell<Option<CompositorKind>>,
}

impl Capabilities {
    /// Builds channels and returns both halves. Controllers start only when config reads their
    /// `mantle` member (ADR-0070 decision 1).
    pub fn new(
        connection: zbus::Connection,
        sound_tx: std::sync::mpsc::SyncSender<PathBuf>,
        idle_tx: UnboundedSender<shared::IdleEvent>,
    ) -> (Self, Signals) {
        let (senders, signals) = Senders::channels();
        let (privacy_tx, privacy_sources) = watch::channel(PrivacySources::default());

        let capabilities = Self {
            android_connect: None,
            network: None,
            bluetooth: None,
            tray: None,
            notifications: None,
            mpris: None,
            sysinfo: None,
            keyboard: None,
            privacy: None,
            appearance: None,
            updates: None,
            battery: None,
            brightness: None,
            radio: None,
            workspaces: None,
            windows: None,
            outputs: None,
            power: None,
            clock: None,
            applications: None,
            folders: None,
            storage: None,
            secrets: None,
            processes: None,
            audio: None,
            idle: None,
            senders,
            idle_tx,
            connection,
            sound_tx,
            privacy_tx: Some(privacy_tx),
            privacy_sources,
            compositor_reader: CompositorReader {
                workspaces: Arc::default(),
                windows: Arc::default(),
                keyboard: keyboard::controller::LayoutSink::new(std::path::Path::new(keyboard::xkb::RULES)),
                reloads: ReloadBell::default(),
                captures: watch::Sender::default(),
                compositor: Default::default(),
            },
        };
        (capabilities, signals)
    }

    /// Spawns the compositor reader on the first call; later calls reuse it. Returns the
    /// detected compositor, if any.
    fn ensure_compositor_reader(&mut self) -> Option<CompositorKind> {
        *self.compositor_reader.compositor.get_or_init(|| {
            let kind = crate::compositor::detect_compositor();
            if let Some(kind) = kind {
                let workspaces_publisher = workspaces::controller::StatePublisher::new(
                    Arc::clone(&self.compositor_reader.workspaces),
                    self.senders.workspaces.clone(),
                    kind,
                );
                let windows_publisher = windows::controller::StatePublisher::new(
                    Arc::clone(&self.compositor_reader.windows),
                    self.senders.windows.clone(),
                    kind.name(),
                );
                kind.backend().spawn_reader(Sinks {
                    workspaces: workspaces_publisher,
                    windows: windows_publisher,
                    keyboard: self.compositor_reader.keyboard.clone(),
                    reloads: self.compositor_reader.reloads.clone(),
                    captures: self.compositor_reader.captures.clone(),
                });
            }
            kind
        })
    }

    /// Stops every program declared with `session_process` and waits for it, the session-lifetime
    /// counterpart to `reap_processes`. A no-op on most shutdowns: the controller exists only
    /// once a config has read `mantle.processes`.
    pub async fn reap_sessions(&self) {
        if let Some(processes) = &self.processes {
            processes.reap_all().await;
        }
    }

    /// Saves `persistent_table` writes still inside their delay. Bounded: a stuck mount must not hold exit.
    pub async fn flush_storage(&self) {
        if let Some(storage) = &self.storage {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), storage.flush()).await;
        }
    }

    /// `RendererFrame::ActivationToken`, for the `invoke_action` before it.
    pub fn activation_token_arrived(&self, id: u32, token: Option<String>) {
        if let Some(notifications) = &self.notifications {
            notifications.activation_token_arrived(id, token);
        }
    }

    /// Tells senders their open notifications are gone. Bounded: a stuck bus must not hold exit.
    pub async fn close_notifications(&self) {
        if let Some(notifications) = &self.notifications {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), notifications.close_all()).await;
        }
    }

    /// `outputs_file`, or its default.
    pub async fn open_outputs(&mut self, path: PathBuf) {
        self.start(Capability::Outputs).await;
        if let Some(outputs) = &self.outputs {
            outputs.open(path);
        }
    }

    /// Undoes a screen change nobody kept, which would otherwise outlive the shell that asked.
    pub async fn undo_unconfirmed_outputs(&self) {
        if let Some(outputs) = &self.outputs {
            outputs.stop().await;
        }
    }

    /// Live `idle` controller, for dropping a departed generation's registrations (ADR-0006); `None`
    /// until a config reads `mantle.idle`.
    pub fn idle(&self) -> Option<&IdleController> {
        self.idle.as_ref()
    }

    /// `secure_submit(network, connect)`: the worker pairs the secret with the intent it holds
    /// (ADR-0029). A request that is never run drops the secret, which zeroizes it.
    pub fn connect_prompted(&self, generation_id: u32, secret: shared::Zeroizing<Vec<u8>>) {
        let connect = move |network: &NetworkController| match network.take_prompted_intent() {
            Some(pending) => {
                let network = network.clone();
                crate::task::spawn(async move { network.connect(pending, secret).await });
            }
            None => debug!(
                "generation {generation_id}'s secure_submit(network, connect) arrived with no intent for the network the prompt names; dropping"
            ),
        };
        let sent = self.network.as_ref().is_some_and(|network| network.send(Box::new(connect)).is_ok());
        if !sent {
            debug!(
                "generation {generation_id}'s secure_submit(network, connect) arrived with no network backend; dropping"
            );
        }
    }

    pub fn submit_pairing(&self, target: String, secret: shared::Zeroizing<Vec<u8>>) {
        if let Some(bluetooth) = &self.bluetooth {
            let _ = bluetooth.send(Box::new(move |controller| {
                if bluetooth::agent::submit(&controller.prompts, &target, secret) {
                    let _ = controller.events.send(bluetooth::BluetoothSignal::PairingChanged);
                }
            }));
        }
    }

    /// `secure_submit(network, vpn_secret)`: one field of the pending VPN secret request.
    pub fn submit_vpn_secret(&self, target: String, secret: shared::Zeroizing<Vec<u8>>) {
        if let Some(network) = &self.network {
            let _ = network.send(Box::new(move |network| network.submit_vpn_secret(&target, secret)));
        }
    }

    /// Drops what a departed generation asked for. Its replacement starts with fresh state (named
    /// state survives only an in-place reload), so nothing else stops its Bluetooth discovery,
    /// cancels its Wi-Fi prompt or drops its folder watches, each a task and a kernel watch. The
    /// worker sends are queued behind that generation's own requests, so none runs after it.
    pub fn forget_departed_requests(&self, departed: u32) {
        if let Some(audio) = &self.audio {
            audio.forget(departed);
        }
        if let Some(bluetooth) = &self.bluetooth {
            let _ = bluetooth.send(Box::new(|bluetooth| bluetooth.set_discovery(false)));
        }
        if let Some(network) = &self.network {
            let _ = network.send(Box::new(|network| {
                network.cancel_connect();
                network.cancel_vpn_secret();
            }));
        }
        if let Some(folders) = &self.folders {
            folders.forget_watches();
        }
    }

    /// ADR-0070 lazy start, re-entrant across generation swaps (decision 3), with each arm a no-op
    /// after construction. Backends that wait on another service build in a [`Worker`].
    pub async fn start(&mut self, capability: Capability) {
        match capability {
            Capability::AndroidConnect => {
                if self.android_connect.is_none() {
                    let bus = session_bus("android_connect stays unavailable").await;
                    self.android_connect = Some(AndroidConnectController::new(
                        bus,
                        android_connect::config::config_dir(),
                        self.senders.android_connect.clone(),
                    ));
                    let _ = self.senders.android_connect.send(());
                }
            }
            // One NetworkManager worker feeds both.
            Capability::Network | Capability::NetworkProfiles => {
                if self.network.as_ref().is_none_or(UnboundedSender::is_closed) {
                    let (events, signals) = unbounded_channel();
                    let (connection, profiles) = (self.connection.clone(), self.senders.network_profiles.clone());
                    let build = async move {
                        NetworkController::new(connection, events, profiles)
                            .await
                            .map_err(|err| {
                                debug!("NetworkManager is unreachable; disabled until the next start: {err}")
                            })
                            .ok()
                    };
                    let handle =
                        |network: NetworkController, signal| async move { network.handle_signal(signal).await };
                    self.network = Some(spawn_worker(build, signals, handle, self.senders.network.clone()));
                }
            }
            Capability::Bluetooth => {
                if self.bluetooth.is_none() {
                    let (events, signals) = unbounded_channel();
                    let build = BluetoothController::new(self.connection.clone(), events);
                    let handle =
                        |bluetooth: BluetoothController, signal| async move { bluetooth.handle_signal(signal).await };
                    self.bluetooth = Some(spawn_worker(
                        async move { Some(build.await) },
                        signals,
                        handle,
                        self.senders.bluetooth.clone(),
                    ));
                }
            }
            // Own session bus; missing it yields `inert`. Tray, Notifications and Mpris push once when
            // built: with no item, notification or player they never speak.
            Capability::Tray => {
                if self.tray.is_none() {
                    self.tray = Some(match session_bus("tray host disabled").await {
                        Some(bus) => TrayController::new(bus, self.senders.tray.clone()).await,
                        None => TrayController::inert(self.senders.tray.clone()),
                    });
                    let _ = self.senders.tray.send(());
                }
            }
            // Own session bus (ADR-0033); queues behind an existing notification owner.
            Capability::Notifications => {
                if self.notifications.is_none() {
                    self.notifications = Some(match session_bus("notifications server disabled").await {
                        Some(bus) => {
                            NotificationsController::new(bus, self.senders.notifications.clone(), self.sound_tx.clone())
                                .await
                        }
                        None => {
                            NotificationsController::inert(self.senders.notifications.clone(), self.sound_tx.clone())
                        }
                    });
                    let _ = self.senders.notifications.send(());
                }
            }
            // Own session bus (ADR-0036); `new` spawns discovery and returns.
            Capability::Mpris => {
                if self.mpris.is_none() {
                    self.mpris = Some(match session_bus("player discovery disabled").await {
                        Some(bus) => MprisController::new(bus, self.senders.mpris.clone()),
                        None => MprisController::inert(),
                    });
                    let _ = self.senders.mpris.send(());
                }
            }
            // Three dormant poll tasks until `sysinfo:configure` (ADR-0035).
            Capability::Sysinfo => {
                if self.sysinfo.is_none() {
                    self.sysinfo = Some(SysinfoController::new(
                        PathBuf::from("/proc"),
                        PathBuf::from("/sys/class/hwmon"),
                        self.senders.sysinfo.clone(),
                    ));
                }
            }
            // No `*::kbd_backlight` LED -> `nil`; missing lock source -> `false` (ADR-0034).
            Capability::Keyboard => {
                if self.keyboard.is_none() {
                    // ponytail: a keyboard-only Hyprland config also pays `workspaces`' re-read per
                    // event burst; gate `read_state` on a started consumer if that shows up.
                    let compositor = self.ensure_compositor_reader();
                    let (events, signals) = unbounded_channel();
                    let sink = &self.compositor_reader.keyboard;
                    let _ = sink.events.set(events.clone());
                    // The reader may have written layout before this start, with nobody to signal.
                    let _ = events.send(());
                    let state = Arc::clone(&sink.state);
                    let connection = self.connection.clone();
                    let build = async move {
                        Some(KeyboardController::new(
                            connection,
                            Path::new("/sys/class/leds"),
                            state,
                            compositor,
                            events,
                        ))
                    };
                    let handle = |keyboard: KeyboardController, _| async move { keyboard.snapshot() };
                    self.keyboard = Some(spawn_worker(build, signals, handle, self.senders.keyboard.clone()));
                }
            }
            // Camera `/dev/videoN` inotify plus `/proc` scan, joined with PipeWire camera
            // consumers from `privacy_sources` (ADR-0034); microphone/screencast share that channel (ADR-0137).
            // Screen captures that skip PipeWire come from niri's reader.
            Capability::Privacy => {
                if self.privacy.is_none() {
                    self.ensure_mixer_thread();
                    // No other compositor reports who captures the screen, so none is asked.
                    if crate::compositor::detect_compositor() == Some(CompositorKind::Niri) {
                        self.ensure_compositor_reader();
                    }
                    self.privacy = Some(PrivacyController::new(
                        PathBuf::from("/proc"),
                        Path::new("/dev"),
                        self.privacy_sources.clone(),
                        self.compositor_reader.captures.subscribe(),
                        self.senders.privacy.clone(),
                    ));
                }
            }
            // Own session bus; without one, or a portal, it reports defaults.
            Capability::Appearance => {
                if self.appearance.is_none() {
                    let bus = session_bus("appearance reports defaults").await;
                    self.appearance = Some(AppearanceController::new(bus, self.senders.appearance.clone()));
                }
            }
            // Separate from sysinfo's scheduler, dormant until Lua sets an interval; construction
            // detects the package manager and pushes its name immediately (ADR-0034, ADR-0134).
            Capability::Updates => {
                self.updates.get_or_insert_with(|| UpdatesController::new(self.senders.updates.clone()));
            }
            // UPower DisplayDevice, composite across batteries; no UPower means no push
            // (ADR-0080).
            Capability::Battery => {
                if self.battery.is_none() {
                    self.battery = Some(BatteryController::new(self.connection.clone(), self.senders.battery.clone()));
                }
            }
            // Firmware > platform > raw; no device means no push (see `brightness`).
            Capability::Brightness => {
                if self.brightness.is_none() {
                    self.brightness = Some(BrightnessController::new(
                        PathBuf::from("/sys/class/backlight"),
                        self.connection.clone(),
                        self.senders.brightness.clone(),
                    ));
                }
            }
            // `/dev/rfkill` only; no device means no push (see `radio`).
            Capability::Radio => {
                self.radio
                    .get_or_insert_with(|| RadioController::new(Path::new("/dev/rfkill"), self.senders.radio.clone()));
            }
            // Compositor IPC, shared with `windows` (ADR-0247); no implementor means no push.
            Capability::Workspaces => {
                if self.workspaces.is_none() {
                    let compositor = self.ensure_compositor_reader();
                    self.workspaces = Some(WorkspacesController::new(
                        Arc::clone(&self.compositor_reader.workspaces),
                        compositor,
                        self.senders.workspaces.clone(),
                    ));
                }
            }
            // Shares the same reader with `workspaces`, or falls back to
            // `zwlr_foreign_toplevel_manager_v1` on its own connection (ADR-0247).
            Capability::Windows => {
                if self.windows.is_none() {
                    let compositor = self.ensure_compositor_reader();
                    self.windows = Some(
                        WindowsController::new(
                            Arc::clone(&self.compositor_reader.windows),
                            compositor,
                            self.senders.windows.clone(),
                        )
                        .await,
                    );
                }
            }
            // Its own Wayland connection, and the shared reader for config reloads.
            Capability::Outputs => {
                if self.outputs.is_none() {
                    let compositor = self.ensure_compositor_reader();
                    let (reloads, events) = (&self.compositor_reader.reloads, self.senders.outputs.clone());
                    self.outputs = Some(OutputsController::new(compositor, reloads, events));
                }
            }
            // UPower supplies on_battery/energy_rate; power-profiles-daemon supplies profiles;
            // either may be missing (ADR-0053).
            Capability::Power => {
                self.power
                    .get_or_insert_with(|| PowerController::new(self.connection.clone(), self.senders.power.clone()));
            }
            // The clock, and nothing else since ADR-0136 (ADR-0053).
            Capability::Clock => {
                self.clock.get_or_insert_with(|| ClockController::new(self.senders.clock.clone()));
            }
            // Installed `.desktop` entries plus Unity LauncherEntry badges on the session bus;
            // scans and connects in background and returns before parsing starts.
            Capability::Applications => {
                if self.applications.is_none() {
                    self.applications = Some(ApplicationsController::new(
                        applications::application_dirs(
                            shared::xdg_dir("XDG_DATA_HOME", ".local/share"),
                            std::env::var("XDG_DATA_DIRS").ok(),
                        ),
                        applications::current_locale(),
                        self.senders.applications.clone(),
                    ));
                }
            }
            // `folders:watch` starts work; nothing is listed before it.
            Capability::Folders => {
                self.folders.get_or_insert_with(|| {
                    FoldersController::new(PathBuf::from("/proc"), self.senders.folders.clone())
                });
            }
            // `persistent_table` opens storage on demand.
            Capability::Storage => {
                self.storage.get_or_insert_with(|| StorageController::new(self.senders.storage.clone()));
            }
            // `session_process` declares on demand, the way `persistent_table` opens storage.
            Capability::Processes => {
                self.processes.get_or_insert_with(|| ProcessesController::new(self.senders.processes.clone()));
            }
            Capability::Audio => self.ensure_mixer_thread(),
            // On the roster since ADR-0141. Push immediately after lazy start because a quiet
            // inhibitor watch may never speak. Takes a session bus as well as the system one, to
            // serve `org.freedesktop.ScreenSaver` (ADR-0231) and `org.freedesktop.PowerManagement`;
            // without it those stay unserved.
            Capability::Idle => {
                if self.idle.is_none() {
                    let session_bus =
                        session_bus("org.freedesktop.ScreenSaver and PowerManagement inhibits are unavailable").await;
                    self.idle = Some(
                        IdleController::new(
                            self.connection.clone(),
                            session_bus,
                            self.idle_tx.clone(),
                            self.senders.idle.clone(),
                        )
                        .await,
                    );
                }
                if let Some(idle) = &self.idle {
                    let _ = self.senders.idle.send(idle.snapshot());
                }
            }
            Capability::Secrets => {
                self.secrets.get_or_insert_with(|| SecretsController::new(self.senders.secrets.clone()));
            }
            // Pushes nothing until `audio:set_level_meters` names a device.
            Capability::AudioLevels => self.ensure_mixer_thread(),
            // `LockController` is boot-built in `main.rs` (ADR-0060); polkit starts its agent
            // there, and `greeter` starts in the Supervisor.
            Capability::Lock | Capability::Polkit | Capability::Greeter => {}
        }
    }

    /// Starts the PipeWire mixer once for whichever of `audio`, `audio_levels` or `privacy` asks first.
    fn ensure_mixer_thread(&mut self) {
        let Some(privacy_tx) = self.privacy_tx.take() else { return };
        let (audio_tx, levels_tx) = (self.senders.audio.clone(), self.senders.audio_levels.clone());
        self.audio = Some(audio::Audio::start(audio_tx, privacy_tx, levels_tx));
    }

    /// Pushes one received [`Signal`] from the winning `select!` arm.
    pub fn push(
        &self,
        signal: Signal,
        registry: &socket::GenerationRegistry,
        generation_id: u32,
        last_snapshots: &mut HashMap<Capability, crate::snapshot::Published>,
    ) {
        macro_rules! push {
            ($capability:expr, $state:expr) => {
                push_snapshot(registry, generation_id, last_snapshots, $capability, $state)
            };
        }
        macro_rules! push_held {
            ($capability:ident, $held:expr) => {
                if let Some(controller) = &$held {
                    push!(Capability::$capability, &controller.snapshot());
                }
            };
        }
        // `snapshot` lends these larger states under their lock.
        macro_rules! push_locked {
            ($capability:ident, $held:expr) => {
                if let Some(controller) = &$held {
                    push!(Capability::$capability, &*controller.snapshot());
                }
            };
        }
        match signal {
            Signal::AndroidConnect => push_held!(AndroidConnect, self.android_connect),
            Signal::Audio(state) => push!(Capability::Audio, &state),
            Signal::AudioLevels(state) => push!(Capability::AudioLevels, &state),
            Signal::Network(state) => push!(Capability::Network, &state),
            Signal::NetworkProfiles(state) => push!(Capability::NetworkProfiles, &state),
            Signal::Bluetooth(state) => push!(Capability::Bluetooth, &state),
            Signal::Tray => push_held!(Tray, self.tray),
            Signal::Mpris => push_held!(Mpris, self.mpris),
            Signal::Notifications => push_held!(Notifications, self.notifications),
            Signal::Sysinfo => push_held!(Sysinfo, self.sysinfo),
            Signal::Keyboard(state) => push!(Capability::Keyboard, &state),
            Signal::Battery => push_held!(Battery, self.battery),
            Signal::Brightness => push_held!(Brightness, self.brightness),
            Signal::Radio => push_held!(Radio, self.radio),
            Signal::Workspaces => push_held!(Workspaces, self.workspaces),
            Signal::Windows => push_locked!(Windows, self.windows),
            Signal::Outputs => push_locked!(Outputs, self.outputs),
            Signal::Power => push_held!(Power, self.power),
            Signal::Applications => push_locked!(Applications, self.applications),
            Signal::Folders => push_held!(Folders, self.folders),
            Signal::Storage => push_held!(Storage, self.storage),
            Signal::Processes => push_held!(Processes, self.processes),
            Signal::Clock => push_held!(Clock, self.clock),
            Signal::Privacy => push_held!(Privacy, self.privacy),
            Signal::Appearance => push_held!(Appearance, self.appearance),
            Signal::Updates => push_locked!(Updates, self.updates),
            Signal::Idle(state) => push!(Capability::Idle, &state),
            Signal::Secrets(state) => push!(Capability::Secrets, &state),
        }
    }

    /// Routes a command to its module (ADR-0037). Optional controllers exist only after the config
    /// reads their member (ADR-0070), so missing ones call `log_unstarted`; `lock`, `polkit`
    /// and `greeter` are the Supervisor's, and read-only capabilities have no dispatch.
    pub fn dispatch(&mut self, capability: Capability, envelope: &CommandEnvelope) {
        debug!(2; "dispatching command: {capability} {}", envelope.params.action);
        macro_rules! to {
            ($held:expr, $dispatch:path) => {
                match &$held {
                    Some(controller) => $dispatch(controller, envelope),
                    None => log_unstarted(envelope),
                }
            };
        }
        match capability {
            Capability::AndroidConnect => to!(self.android_connect, android_connect::dispatch),
            Capability::Network => queue(self.network.as_ref(), envelope, network::dispatch),
            Capability::Bluetooth => queue(self.bluetooth.as_ref(), envelope, bluetooth::dispatch),
            Capability::Tray => to!(self.tray, tray::dispatch),
            Capability::Notifications => to!(self.notifications, notifications::dispatch),
            Capability::Mpris => to!(self.mpris, mpris::dispatch),
            Capability::Sysinfo => to!(self.sysinfo, sysinfo::dispatch),
            Capability::Keyboard => queue(self.keyboard.as_ref(), envelope, keyboard::dispatch),
            Capability::Battery => to!(self.battery, battery::dispatch),
            Capability::Brightness => to!(self.brightness, brightness::dispatch),
            Capability::Radio => to!(self.radio, radio::dispatch),
            Capability::Workspaces => to!(self.workspaces, workspaces::dispatch),
            Capability::Windows => to!(self.windows, windows::dispatch),
            Capability::Outputs => to!(self.outputs, outputs::dispatch),
            Capability::Power => to!(self.power, power::dispatch),
            Capability::Updates => to!(self.updates, updates::dispatch),
            Capability::Applications => to!(self.applications, applications::dispatch),
            Capability::Folders => to!(self.folders, folders::dispatch),
            Capability::Storage => to!(self.storage, storage::dispatch),
            Capability::Processes => to!(self.processes, processes::dispatch),
            Capability::Audio => to!(self.audio, audio::dispatch),
            Capability::Idle => to!(self.idle, idle::dispatch),
            Capability::Clock => to!(self.clock, clock::dispatch),
            // Answered in `Supervisor::dispatch_capability_command`, where their controllers live
            // beside the state pushes and lock phase they change.
            Capability::Lock | Capability::Polkit | Capability::Greeter => {}
            // Read-only: no action enum; a named command is malformed Renderer input.
            Capability::Appearance
            | Capability::AudioLevels
            | Capability::NetworkProfiles
            | Capability::Privacy
            | Capability::Secrets => {
                debug!(
                    "{capability}: read-only capability received a command from generation {}; dropping",
                    envelope.params.generation_id
                )
            }
        }
    }

    pub fn store_secret(&self, name: String, secret: shared::Zeroizing<Vec<u8>>) {
        if let Some(secrets) = &self.secrets {
            secrets.store(name, secret);
        }
    }
}

#[cfg(test)]
mod tests {
    use shared::{SupervisorFrame, Zeroizing};
    use tokio::sync::mpsc;

    use super::*;
    use crate::capabilities::bluetooth::controller::tests::{pin_entry, serve_bluez};
    use crate::capabilities::network::tests::prompted;
    use crate::capabilities::test_support::{PrivateBus, envelope, private_bus, within};

    /// The generation every test speaks for, as `envelope` stamps it.
    const GENERATION: u32 = 7;

    /// `Capabilities` as `main.rs` holds it, plus a registered Renderer for generation 7 that
    /// [`Shell::until`] reads its snapshots from.
    struct Shell {
        capabilities: Capabilities,
        signals: Signals,
        registry: socket::GenerationRegistry,
        frames: mpsc::Receiver<Vec<u8>>,
        last_snapshots: HashMap<Capability, crate::snapshot::Published>,
    }

    impl Shell {
        fn new(connection: zbus::Connection) -> Self {
            let (sound_tx, _) = std::sync::mpsc::sync_channel(1);
            let (idle_tx, _) = unbounded_channel();
            let (capabilities, signals) = Capabilities::new(connection, sound_tx, idle_tx);
            let registry = socket::GenerationRegistry::default();
            let (tx, frames) = mpsc::channel(64);
            registry.register(GENERATION, tx, Default::default());
            Self { capabilities, signals, registry, frames, last_snapshots: HashMap::new() }
        }

        fn dispatch(&mut self, capability: Capability, action: &str, arguments: Vec<serde_json::Value>) {
            self.capabilities.dispatch(capability, &envelope(capability, action, arguments));
        }

        fn push(&mut self, signal: Signal) {
            self.capabilities.push(signal, &self.registry, GENERATION, &mut self.last_snapshots);
        }

        /// Snapshots that reached the Renderer since the last read, as `(capability, payload)`.
        fn received(&mut self) -> Vec<(String, serde_json::Value)> {
            let mut received = Vec::new();
            while let Ok(bytes) = self.frames.try_recv() {
                if let SupervisorFrame::StateSnapshot(snapshot) = serde_json::from_slice(&bytes).unwrap() {
                    received.push((snapshot.capability, snapshot.payload));
                }
            }
            received
        }

        /// Pushes each signal as the main loop does until `capability`'s snapshot satisfies `done`,
        /// and returns that payload. Equal payloads are deduplicated and bursts fold, so this waits
        /// on state, never on a count of frames.
        async fn until(
            &mut self,
            capability: Capability,
            done: impl Fn(&serde_json::Value) -> bool,
        ) -> serde_json::Value {
            within(async {
                loop {
                    let signal = self.signals.next().await.expect("Capabilities holds every sender");
                    self.push(signal);
                    let wanted = self.received().into_iter().rev().find(|(name, _)| name == capability.as_str());
                    if let Some((_, payload)) = wanted
                        && done(&payload)
                    {
                        return payload;
                    }
                }
            })
            .await
        }
    }

    async fn shell() -> (Shell, PrivateBus) {
        let bus = private_bus().await;
        (Shell::new(bus.connection().await), bus)
    }

    /// A command reaches a capability only once it started; its state then reaches the Renderer, and
    /// a departed generation's watches are dropped.
    #[tokio::test]
    async fn folders_start_on_demand_take_commands_push_and_forget_a_departed_generation() {
        let (mut shell, _bus) = shell().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();

        shell.dispatch(Capability::Folders, "watch", vec![path.clone().into()]);
        shell.capabilities.start(Capability::Folders).await;
        shell.push(Signal::Folders);
        assert_eq!(
            shell.received(),
            [("folders".into(), serde_json::json!({ "watched": {} }))],
            "nothing was watched before the start"
        );

        shell.dispatch(Capability::Folders, "watch", vec![path.clone().into()]);
        shell.until(Capability::Folders, |payload| payload["watched"].get(&path).is_some()).await;

        shell.capabilities.forget_departed_requests(GENERATION);
        shell.until(Capability::Folders, |payload| payload["watched"].as_object().is_some_and(|w| w.is_empty())).await;
    }

    /// `reap_sessions` stops a running session process and waits for it, so its exit is recorded
    /// before the Supervisor goes.
    #[tokio::test]
    async fn reap_sessions_stops_and_awaits_every_session_process() {
        let (mut shell, _bus) = shell().await;
        shell.capabilities.start(Capability::Processes).await;
        shell.dispatch(Capability::Processes, "declare", vec!["spin".into()]);
        // Builtins only, and it ends by itself (in seconds) should a broken reap leave it running.
        let spin = "i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done";
        shell.dispatch(
            Capability::Processes,
            "start",
            vec!["spin".into(), "/bin/sh".into(), serde_json::json!(["-c", spin])],
        );
        shell.until(Capability::Processes, |payload| payload["sessions"]["spin"]["running"] == true).await;

        shell.capabilities.reap_sessions().await;
        shell.push(Signal::Processes);
        let (_, payload) = shell.received().pop().expect("the reaped state reaches the Renderer");
        let spin = &payload["sessions"]["spin"];
        assert_eq!(
            (&spin["running"], &spin["exit_code"]),
            (&false.into(), &serde_json::Value::Null),
            "killed, not finished: {spin}"
        );
    }

    /// A click's token reaches the sender, which also hears that its notifications are gone before the
    /// Supervisor goes.
    #[tokio::test]
    async fn senders_hear_a_clicks_token_and_the_close_at_exit() {
        use futures_util::StreamExt;
        let (mut shell, bus) = shell().await;
        let (senders, sound_tx) =
            (shell.capabilities.senders.notifications.clone(), shell.capabilities.sound_tx.clone());
        let controller = NotificationsController::new(bus.connection().await, senders, sound_tx).await;
        shell.capabilities.notifications = Some(controller);
        let client = bus.connection().await;
        let (name, path) = (notifications::NOTIFICATIONS_BUS_NAME, notifications::NOTIFICATIONS_OBJECT_PATH);
        let proxy = zbus::Proxy::new(&client, name, path, name).await.unwrap();
        let mut closed = proxy.receive_signal("NotificationClosed").await.unwrap();
        let hints = HashMap::<String, zbus::zvariant::Value<'_>>::new();
        let mut sent = Vec::new();
        for _ in 0..2 {
            let message = ("app", 0u32, "", "summary", "", Vec::<String>::new(), &hints, 0i32);
            sent.push((proxy.call::<_, _, u32>("Notify", &message).await.unwrap(), 4u32));
        }
        let mut tokens = proxy.receive_signal("ActivationToken").await.unwrap();
        let message = ("app", 0u32, "", "summary", "", vec!["default", ""], &hints, 0i32);
        let clicked = proxy.call::<_, _, u32>("Notify", &message).await.unwrap();
        shell.dispatch(Capability::Notifications, "invoke_action", vec![clicked.into(), "default".into()]);
        shell.capabilities.activation_token_arrived(clicked, Some("token".into()));
        let heard = within(tokens.next()).await.unwrap().body().deserialize::<(u32, String)>().unwrap();
        assert_eq!(heard, (clicked, "token".into()));
        within(closed.next()).await.unwrap();

        shell.capabilities.close_notifications().await;
        let mut heard = Vec::new();
        for _ in &sent {
            heard.push(within(closed.next()).await.unwrap().body().deserialize::<(u32, u32)>().unwrap());
        }
        assert_eq!(heard, sent);
    }

    const MAC: &str = "AA:AA:AA:AA:AA:AA";

    /// Bluetooth builds in a worker that queues commands, takes a PIN from `secure_submit`, and stops
    /// the discovery a departed generation started.
    #[tokio::test]
    async fn bluetooth_queues_commands_takes_a_pin_and_stops_a_departed_generations_discovery() {
        let (mut shell, bus) = shell().await;
        let (calls, mut received) = mpsc::unbounded_channel();
        let _bluez = serve_bluez(&bus, &[(MAC, false)], calls).await;
        shell.capabilities.start(Capability::Bluetooth).await;
        assert_eq!(within(received.recv()).await.as_deref(), Some("KeyboardDisplay"));

        shell.dispatch(Capability::Bluetooth, "start_discovery", vec![]);
        assert_eq!(within(received.recv()).await.as_deref(), Some("StartDiscovery"));
        // `set_discovery(false)` reconciles from the adapter's cached `Discovering`.
        shell.until(Capability::Bluetooth, |payload| payload["discovering"] == true).await;
        shell.capabilities.forget_departed_requests(GENERATION);
        // Each adapter signal the worker handles reconciles discovery as well, so another
        // `StartDiscovery` may come first.
        within(async { while received.recv().await.expect("bluez is alive") != "StopDiscovery" {} }).await;

        let (planted, prompt) = tokio::sync::oneshot::channel();
        let worker = shell.capabilities.bluetooth.as_ref().unwrap();
        worker.send(Box::new(move |controller| planted.send(pin_entry(controller, "1", MAC)).unwrap())).unwrap();
        let answer = within(prompt).await.unwrap();
        shell.capabilities.submit_pairing(format!("1/{MAC}"), Zeroizing::new(b"1234".to_vec()));
        let pin = within(answer).await.unwrap().expect("a valid PIN is passed on");
        assert_eq!(pin.as_slice(), b"1234");
    }

    /// The network worker around `network`'s fixture, with a password prompt up for `home` and a
    /// VPN secret request pending, and the state that showed both; the handle resolves to whether
    /// the user declined that request.
    async fn network_shell() -> (Shell, serde_json::Value, tokio::task::JoinHandle<bool>, zbus::Connection) {
        let (controller, events, peer, vpn) = prompted().await;
        let mut shell = Shell::new(peer.clone());
        let handle = |network: NetworkController, signal| async move { network.handle_signal(signal).await };
        let build = async move { Some(controller) };
        shell.capabilities.network =
            Some(spawn_worker(build, events, handle, shell.capabilities.senders.network.clone()));
        let prompting =
            |payload: &serde_json::Value| payload["password_ssid"] == "home" && !payload["vpn_secret"].is_null();
        let payload = shell.until(Capability::Network, prompting).await;
        (shell, payload, vpn, peer)
    }

    /// The typed key goes to NetworkManager with the join; the fake has no `UpdateUnsaved`, so the
    /// join fails there, which is how its arrival shows.
    #[tokio::test]
    async fn a_prompted_password_runs_the_join_it_was_typed_for() {
        let (mut shell, _, _vpn, _peer) = network_shell().await;
        shell.capabilities.connect_prompted(GENERATION, Zeroizing::new(b"hunter22".to_vec()));
        let payload = shell.until(Capability::Network, |payload| !payload["connect_error"].is_null()).await;
        assert!(payload["password_ssid"].is_null(), "{payload}");
        let error = &payload["connect_error"];
        assert_eq!(error["ssid"], "home");
        assert!(error["message"].as_str().unwrap().contains("UpdateUnsaved"), "{error}");
    }

    #[tokio::test]
    async fn a_vpn_secret_answers_networkmanager() {
        let (shell, payload, vpn, _peer) = network_shell().await;
        let id = payload["vpn_secret"]["id"].as_str().unwrap();
        shell.capabilities.submit_vpn_secret(format!("{id}/password"), Zeroizing::new(b"hunter22".to_vec()));
        assert!(!within(vpn).await.unwrap(), "NetworkManager is answered, not declined");
    }
}
