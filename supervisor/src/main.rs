#[cfg_attr(not(test), macro_use)]
extern crate shared;

mod action;
mod capabilities;
mod cli;
mod compositor;
mod control_client;
mod debounce;
mod generation;
mod instance;
mod log;
mod memory;
mod pam_worker;
mod polkit;
mod process;
mod setup;
mod snapshot;
mod socket;
// LuaCATS stub and capability page generator for tests only. `setup` reports stale stubs to users.
#[cfg(test)]
mod stubs;
mod supervisor;
mod termination;
mod watcher;

use std::error::Error;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) use action::parse_action;
use capabilities::Capabilities;
use capabilities::lock::{self, LockController};
use generation::{Renderer, renderer_binary_path};
use polkit::PolkitAgent;
use shared::{Capability, RendererFrame, SupervisorFrame, debug, error, notice, warn};
use socket::send_frame_logged;
use supervisor::Supervisor;

/// Watcher delay after the last relevant `shell.lua` change, coalescing multi-event saves
/// (ADR-0024).
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);

/// Only the authoritative Renderer and control clients may dispatch; a replaced Renderer can still
/// have frames in flight. `CallResult` is exempt: an `mantle call` dispatched before a respawn is
/// answered by the generation it was asked, which by then may be the replaced one, and that answer
/// is correct. `CallRoutes::answer` applies the stricter test this cannot: it refuses any
/// generation other than the one the call went to. Dropping the frame here instead would strand the
/// caller until its deadline.
fn frame_may_dispatch(frame: &RendererFrame, generation_id: u32, authoritative_generation_id: u32) -> bool {
    matches!(frame, RendererFrame::CallResult(_))
        || generation_id == authoritative_generation_id
        || generation_id == shared::CONTROL_CLIENT_GENERATION
}

/// Sends the request `id` to the onscreen generation and records it, so `call_routes` can check the
/// answer came from the generation asked.
fn send_to_authoritative(supervisor: &Supervisor, call_routes: &socket::CallRoutes, id: u64, frame: SupervisorFrame) {
    let generation_id = supervisor.authoritative.generation_id;
    call_routes.dispatched(id, generation_id);
    if !send_frame_logged(&supervisor.registry, generation_id, &frame) {
        call_routes.fail(id, generation_id, "the shell is not connected right now; try again in a moment");
    }
}

/// The frame `main`'s loop dispatches, or `None` once handled here or dropped. Before the
/// stale-generation filter, from any Renderer: a report counts only for the lock it names, and a
/// `lock()` read after its Renderer died still locks. Its other lock commands are filtered.
fn route_inbound(supervisor: &mut Supervisor, generation_id: u32, frame: RendererFrame) -> Option<RendererFrame> {
    use shared::action::{LockAction, decode};
    match frame {
        RendererFrame::LockReport(report) => supervisor.record_lock_report(generation_id, report),
        RendererFrame::Command(envelope)
            if envelope.params.capability == Capability::Lock.as_str()
                && matches!(decode(&envelope.params.action, &envelope.params.arguments), Ok(LockAction::Lock)) =>
        {
            supervisor.request_lock()
        }
        frame => {
            // No Renderer is live during a cooldown, so only control clients and call answers dispatch.
            let authoritative = supervisor.authoritative.generation_id;
            let live = supervisor.respawn_at.map_or(authoritative, |_| shared::CONTROL_CLIENT_GENERATION);
            if frame_may_dispatch(&frame, generation_id, live) {
                return Some(frame);
            }
            debug!("dropping a frame from stale generation {generation_id} (authoritative is {authoritative})");
        }
    }
    None
}

/// Sleeps until the session lock's next deadline, or forever without one.
async fn lock_timer(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// Logs a command for a controller never built (ADR-0070). A config cannot reach this: reading
/// `mantle.<name>` sends the start before its first action on the same socket. This is a buggy Renderer
/// or hand-written frame, so name the capability instead of staying silent.
pub(crate) fn log_unstarted(envelope: &shared::CommandEnvelope) {
    let params = &envelope.params;
    warn!(
        "generation {}'s mantle.{}:{}() arrived before anything started {}; dropping",
        params.generation_id, params.capability, params.action, params.capability
    );
}

/// Starts `command`'s child in its own session with every inherited fd above stderr closed on exec.
/// A launcher's stray fds (a held `flock`, say) would otherwise live as long as the shell and its Renderer.
fn new_session_without_inherited_fds(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: runs in the forked child where only this thread exists; `setsid` is async-signal-safe
    // and touches no Rust state.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
    without_inherited_fds(command);
}

/// Closes every fd above stderr on `command`'s exec, the instance lock and D-Bus sockets included.
fn without_inherited_fds(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `close_range` is async-signal-safe and touches no Rust state. An old kernel without it
    // just keeps the fds.
    unsafe {
        command.pre_exec(|| {
            libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC);
            Ok(())
        })
    };
}

/// Set on the `mantle` a protocol mismatch re-executes (#104): the protocol of the Supervisor that
/// did, so the next one can tell whether the exec changed anything.
const REEXEC_ENV: &str = "MANTLE_REEXEC_FROM";

/// After an exit on `code`, the command that runs the `mantle` installed at `exe` in this process's
/// place with the start's `argv`, `argv[0]` included, and `stdio`: only for a Renderer refused for its protocol, and not
/// when `reexec_from` names this Supervisor's own, as then the exec changed nothing and another would
/// loop. A cold start: the next Supervisor retakes the session lock from its marker (ADR-0060).
fn reexec_command(
    code: i32,
    exe: Result<&Path, &std::io::Error>,
    argv: impl IntoIterator<Item = std::ffi::OsString>,
    reexec_from: Option<u32>,
    detached: bool,
    stdio: [std::os::fd::OwnedFd; 2],
) -> Option<std::process::Command> {
    if code != shared::EXIT_PROTOCOL_MISMATCH {
        return None;
    }
    if reexec_from == Some(shared::PROTOCOL_VERSION) {
        error!(
            "the installed renderer still speaks another protocol after a re-exec; start mantle once the upgrade finishes"
        );
        return None;
    }
    let exe = exe.inspect_err(|err| error!("cannot find mantle to re-execute: {err}; start it again")).ok()?;
    let [stdout, stderr] = stdio;
    let mut command = std::process::Command::new(exe);
    let mut argv = argv.into_iter();
    // As launched, so a `/proc/<pid>/cmdline` matcher still finds it.
    if let Some(arg0) = argv.next() {
        std::os::unix::process::CommandExt::arg0(&mut command, arg0);
    }
    command.args(argv).env(REEXEC_ENV, shared::PROTOCOL_VERSION.to_string()).stdout(stdout).stderr(stderr);
    if detached {
        command.env(DETACHED_ENV, "1");
    }
    without_inherited_fds(&mut command);
    Some(command)
}

/// Set by [`detach_self`] on its child only, so `started` can say "(detached)" without guessing
/// from session leadership, which `setsid`, systemd and a TTY login all share.
const DETACHED_ENV: &str = "MANTLE_DETACHED_CHILD";

/// Whether `value` is the marker [`detach_self`] sets.
fn is_detach_marker(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Reads and removes the marker `name`, so nothing the Supervisor spawns inherits it.
fn take_marker(name: &str) -> Option<std::ffi::OsString> {
    let value = std::env::var_os(name);
    // SAFETY: first thing in `main`, before any thread exists.
    unsafe { std::env::remove_var(name) };
    value
}

/// `mantle -d`: re-exec in a new session and return once it holds its instance, so the terminal
/// gets its prompt back and `mantle log -f` finds it.
///
/// One `setsid`, not [`process::spawn_detached`]'s double fork: that orphans a grandchild while the
/// Supervisor lives on, whereas this child is the Supervisor. `/dev/null` for all three streams
/// leaves `log::capture` a descriptor with nothing to preserve, so a detached shell writes its log
/// without a drain thread behind it (ADR-0199).
fn detach_self(root: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let mut command = in_own_scope(&std::env::current_exe()?, std::env::var_os("XDG_RUNTIME_DIR"));
    command
        .env(DETACHED_ENV, "1")
        .args(std::env::args().skip(1).filter(|arg| arg != "-d" && arg != "--detach"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    new_session_without_inherited_fds(&mut command);
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    // The log too: it lands after the lock, and until then `mantle log` would pick another shell.
    while !instance::list(root).iter().any(|i| i.pid == child.id() && i.live && i.has_log) {
        let exited = child.try_wait()?;
        if exited.is_some() || std::time::Instant::now() > deadline {
            let why = exited.map_or("still starting after 5s".to_string(), |status| status.to_string());
            return Err(format!("the detached shell did not start ({why}); run `mantle` without -d to see why").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("{}", child.id());
    Ok(())
}

/// The command that runs `exe`, through `systemd-run --scope` when a systemd user manager runs
/// (its socket under `runtime_dir`). `setsid` leaves the shell in its launcher's cgroup, so stopping
/// that unit, such as a terminal app closing, killed the shell with it; the scope gives it its own.
/// `systemd-run` execs `exe` in place, so the child's pid stays the Supervisor's.
fn in_own_scope(exe: &Path, runtime_dir: Option<std::ffi::OsString>) -> std::process::Command {
    if !runtime_dir.is_some_and(|dir| Path::new(&dir).join("systemd/private").exists()) {
        return std::process::Command::new(exe);
    }
    let mut command = std::process::Command::new("systemd-run");
    command.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(exe);
    command
}

fn main() -> Result<(), Box<dyn Error>> {
    // One arena: the workers otherwise keep ~2 MiB of freed chunks each.
    // SAFETY: plain FFI, before any thread (log tee included) exists.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    let detached = is_detach_marker(take_marker(DETACHED_ENV).as_deref());
    let reexec_from = take_marker(REEXEC_ENV).and_then(|from| from.to_str()?.parse::<u32>().ok());
    if std::env::var_os(pam_worker::WORKER_ENV).is_some() {
        return pam_worker::run_worker();
    }
    if let Some(pid) = std::env::var_os(memory::nvml::PID_ENV) {
        memory::nvml::run_child(&pid);
        return Ok(());
    }

    let args = match cli::utf8_args(std::env::args_os()).and_then(cli::parse) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("mantle: {message}\n\n{}", cli::HELP);
            std::process::exit(2);
        }
    };

    // Resolved once, so retargeting a symlink moves nothing under a running shell (ADR-0222).
    let config_dir = || {
        let dir = args.config_dir.clone().map_or_else(shared::config_dir, Ok)?;
        std::io::Result::Ok(std::fs::canonicalize(&dir).unwrap_or(dir))
    };
    let (explicit, pid) = (args.config_dir.is_some(), args.pid);
    let instance = |log: bool| -> Result<instance::Instance, Box<dyn Error>> {
        let (instances, config) = (instance::list(&shared::runtime_root()?), config_dir()?);
        let selected = if log {
            let (selected, note) = instance::select_log(&instances, pid, explicit.then_some(&*config))?;
            if let Some(note) = note {
                eprintln!("mantle: {note}");
            }
            selected
        } else {
            instance::select_command(&instances, pid, &config, explicit)?
        };
        Ok(selected.clone())
    };

    match args.command {
        cli::Command::Help => {
            print!("{}", cli::HELP);
            Ok(())
        }
        cli::Command::Version => {
            println!("mantle {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        cli::Command::Init { force } => setup::run(&config_dir()?, force),
        cli::Command::SetState(set) => control_client::send(set, &instance(false)?.dir),
        cli::Command::Call { name, arguments } => control_client::call(&name, arguments, &instance(false)?.dir),
        cli::Command::Input(inject) => control_client::inject(inject, &instance(false)?.dir),
        cli::Command::ListDeclared(declared) => control_client::list(declared, &instance(false)?.dir),
        cli::Command::Log { follow } => {
            let colour = std::io::IsTerminal::is_terminal(&std::io::stdout());
            log::print(&instance(true)?.dir, follow, colour, &mut std::io::stdout().lock())
        }
        cli::Command::List => {
            let mut running: Vec<_> = instance::list(&shared::runtime_root()?).into_iter().filter(|i| i.live).collect();
            if running.is_empty() {
                return Err("no shell is running".into());
            }
            running.sort_by_key(|running| running.started);
            println!("PID     UPTIME  DIR                    CONFIG");
            for running in running {
                let uptime = instance::format_uptime(running.started.elapsed().unwrap_or_default());
                let dir = running.dir.file_name().unwrap_or_default().to_string_lossy();
                println!("{:<7} {uptime:<7} {dir:<22} {}", running.pid, running.config.display());
            }
            Ok(())
        }
        cli::Command::Stop => instance::stop(&instance(false)?, instance::STOP_WAIT),
        cli::Command::Check => match setup::check(&config_dir()?) {
            Ok(report) => {
                print!("{report}");
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        },
        cli::Command::Run => {
            let root = shared::runtime_root()?;
            if args.detach {
                return detach_self(&root);
            }
            let config_dir = config_dir()?;
            let (dir, _lock) = instance::claim(&root, std::process::id(), &config_dir)?;
            // Before `capture` replaces them, for a re-exec to hand back (#104). The path too: after
            // an upgrade `current_exe()` reads "(deleted)", and `/proc/self/exe` is the old binary.
            let exe = std::env::current_exe();
            let stdio =
                [std::io::stdout().as_fd().try_clone_to_owned()?, std::io::stderr().as_fd().try_clone_to_owned()?];
            // Every runtime diagnostic from here on, and every Renderer that inherits these
            // descriptors (ADR-0199). Argument parsing has already had its say above, so a
            // detached run still loses a `-c` substitution notice.
            log::capture(&dir)?;
            // After `capture`, never before: the colour rule asks whether stderr is a terminal, and
            // by now it is the log or a pipe onto it, so the macros write the plain bytes the file
            // wants and `log::tee` paints the terminal's copy. Untagged: the Supervisor is most of
            // the log.
            shared::log::init("", args.verbose);
            if let Some(from) = reexec_from {
                notice!("re-executed by a Supervisor on protocol {from} whose renderer spoke another");
            }
            // Exit explicitly: `run_supervisor` has finished its teardown, and dropping the runtime
            // would wait on blocking tasks. Two workers, not one per core (ADR-0124), cover
            // socket/D-Bus/inotify/timer waits; the blocking pool is separate. A twenty-core laptop
            // otherwise used twenty bar-serving threads.
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            let code = runtime.block_on(run_supervisor(dir, config_dir, args.profile, args.verbose, detached))?;
            // ponytail: a SIGTERM during the teardown is swallowed, so `mantle stop` then sees a new
            // Supervisor; watch signals past the loop if that bites.
            let argv = std::env::args_os();
            if let Some(mut command) = reexec_command(code, exe.as_deref(), argv, reexec_from, detached, stdio) {
                let log = std::io::stderr().as_fd().try_clone_to_owned();
                let err = std::os::unix::process::CommandExt::exec(&mut command);
                // The exec swapped stdio back before failing; the log is where this belongs. Best
                // effort: the exit status, 76, matters more than the line.
                if let Ok(log) = log {
                    let _ = nix::unistd::dup2_stderr(&log);
                }
                error!("could not re-execute mantle: {err}; start it again to run the installed pair");
            }
            std::process::exit(code);
        }
    }
}
async fn run_supervisor(
    dir: PathBuf,
    config_dir: PathBuf,
    profile: Option<u64>,
    verbose: u8,
    detached: bool,
) -> Result<i32, Box<dyn Error>> {
    let connection = capabilities::with_call_timeout(zbus::connection::Builder::system()).await?;

    // Hand freed chunks back; PSS, not peak, is what stays.
    #[cfg(target_env = "gnu")]
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            // SAFETY: plain FFI.
            unsafe { libc::malloc_trim(0) };
        }
    });

    let (tx, mut agent_requests) = tokio::sync::mpsc::unbounded_channel();
    let mut polkit_agent = PolkitAgent::new(tx);
    let (polkit_events_tx, mut polkit_events) = tokio::sync::mpsc::unbounded_channel::<(u64, shared::PamMessage)>();

    // Notifications' sound player (ADR-0033): one `std::sync::mpsc` recv loop with no connection,
    // so it stays eager and config cannot gate it.
    let (sound_tx, sound_rx) = std::sync::mpsc::sync_channel::<PathBuf>(1);
    std::thread::spawn(move || capabilities::notifications::run_sound_player(sound_rx));

    // Idle (ADR-0032): notify uses its own Wayland connection so idle authority survives Renderer
    // crash/reload (ADR-0010); inhibit uses the shared one. Threshold events go to the generation
    // that registered them rather than into a snapshot, so this receiver stays separate from
    // `Signals`.
    let (idle_signal_tx, mut idle_signals) = tokio::sync::mpsc::unbounded_channel::<shared::IdleEvent>();

    let _ = capabilities::shm_icons::INSTANCE_DIR.set(dir.clone());
    // Every capability's channel/controller (ADR-0076). `capabilities` owns running capabilities
    // and senders; `signals` is the receiver this loop awaits. An unread capability's sender never
    // sends, so it never wakes the loop.
    let (capabilities, mut signals) = Capabilities::new(connection.clone(), sound_tx, idle_signal_tx);
    let (icon_theme_tx, mut icon_themes) = tokio::sync::mpsc::unbounded_channel();
    capabilities::appearance::spawn_icon_theme(icon_theme_tx);

    let socket_path = shared::control_socket_path(&dir);
    let (registry, call_routes, mut inbound_frames, mut connected) = socket::spawn_listener(&socket_path)?;
    let mut kill_requests = registry.kill_requests();

    // Lock (ADR-0042, ADR-0052): the Renderer holds and paints `ext_session_lock_v1`; `Supervisor`
    // decides every `SetSessionLock`.
    let lock = LockController::new();
    // `loginctl lock-session` in, `LockedHint` out (ADR-0138). Subscribe here, before a key press,
    // rather than after config happens to read a member.
    let (logind_lock_tx, mut logind_lock_requests) = tokio::sync::mpsc::unbounded_channel::<()>();
    let session_bridge = lock::logind::SessionBridge::new(connection.clone(), logind_lock_tx).await;
    // From boot, so a suspend before the first Renderer is up still waits to learn whether it can
    // lock. One that cannot answers at once (ADR-0385).
    let (sleep_events_tx, mut sleep_events) = tokio::sync::mpsc::unbounded_channel();
    let bound = lock::sleep::LOCK_BEFORE_SLEEP;
    tokio::spawn(lock::sleep::delay_sleep_until_locked(connection.clone(), sleep_events_tx, bound));
    let (pam_events_tx, mut pam_events) = tokio::sync::mpsc::unbounded_channel::<(u64, shared::PamMessage)>();
    let (process_done_tx, mut process_done) = tokio::sync::mpsc::unbounded_channel::<(u32, u64)>();

    let mut reload_events = watcher::spawn_watcher(&config_dir, RELOAD_DEBOUNCE)?;

    // Generation 0 is boot-spawned by the Supervisor (ADR-0025); without it there is no shell, so
    // failure is fatal.
    // A user's own glvnd choice wins.
    let egl_vendor = ["__EGL_VENDOR_LIBRARY_DIRS", generation::EGL_VENDOR_ENV]
        .iter()
        .all(|name| std::env::var_os(name).is_none())
        .then(|| generation::nvidia_egl_vendor(Path::new("/sys"), Path::new("/usr/share/glvnd/egl_vendor.d")))
        .flatten();
    let renderer = Renderer::new(renderer_binary_path()?, &dir, &config_dir, profile, verbose, egl_vendor);
    let boot_child = renderer.spawn(0)?;
    // Immediately, and before the child can have finished starting: generation 0 belongs to this
    // pid, and the listener refuses any other process claiming it (`socket::GenerationRegistry`).
    if let Some(pid) = boot_child.id() {
        registry.expect_generation(0, nix::unistd::Pid::from_raw(pid as i32));
        let argv: String = std::env::args().skip(1).map(|arg| format!(" {arg}")).collect();
        let detached = if detached { " (detached)" } else { "" };
        notice!("started `mantle{argv}`{detached} on {}; renderer pid {pid}", config_dir.display());
    }

    let mut supervisor = Supervisor::new(
        registry,
        boot_child,
        renderer,
        capabilities,
        lock,
        lock::SessionLockedFlag::at(shared::session_locked_flag_path()?),
        session_bridge,
        pam_events_tx.clone(),
        polkit_events_tx,
        process_done_tx,
    );

    // Without this, a terminating signal kills the Supervisor and orphans a headless Renderer.
    let mut terminations = termination::watch()?;
    let mut memory_sampler = memory::sampler(profile.map(Duration::from_secs));

    loop {
        let lock_deadline = supervisor.next_lock_deadline();
        tokio::select! {
            Some(termination::Received { signal, sender }) = terminations.recv() => {
                if matches!(signal, nix::sys::signal::Signal::SIGINT | nix::sys::signal::Signal::SIGTERM) {
                    notice!("{signal} received from {sender}, shutting down");
                } else {
                    error!("{signal} received from {sender}, shutting down");
                }
                break;
            }
            // ADR-0058 decision 1: dead and healthy-idle Renderers both send no frames; without
            // this arm `select!` cannot distinguish them. Off during a cooldown: a reaped child's
            // `wait` answers at once.
            status = supervisor.authoritative.child.wait(), if supervisor.respawn_at.is_none() => {
                if supervisor.replace_departed_renderer(status).await {
                    break;
                }
            }
            _ = tokio::time::sleep_until(supervisor.respawn_at.unwrap_or_else(std::time::Instant::now).into()), if supervisor.respawn_at.is_some() => {
                if supervisor.respawn_renderer().await {
                    break;
                }
            }
            Some(_) = memory::tick_sampler(&mut memory_sampler) => {
                memory::log_sample(
                    "steady state",
                    supervisor.authoritative.generation_id,
                    &supervisor.authoritative.child,
                    supervisor.snapshot_sizes(),
                );
            }
            Some(request) = agent_requests.recv() => supervisor.handle_polkit_request(request),
            Some((serial, message)) = polkit_events.recv() => supervisor.record_polkit_message(serial, message),
            Some(generation_id) = connected.recv() => supervisor.hydrate(generation_id),
            Some(generation_id) = kill_requests.recv() => supervisor.kill_hung_up(generation_id),
            Some(theme) = icon_themes.recv() => supervisor.set_icon_theme(theme),
            // One arm per snapshot capability (ADR-0076); `Signals::next` is cancel-safe.
            Some(signal) = signals.next() => supervisor.push_capability_signal(signal),
            Some(event) = idle_signals.recv() => {
                // Route to the generation whose `register_threshold` fired (`event.generation_id`),
                // not the authoritative one (ADR-0006). Send raw `IdleEvent`, not the
                // StateSnapshot/revision path: a threshold crossing is an event, not state (ADR-0032).
                send_frame_logged(&supervisor.registry, event.generation_id, &SupervisorFrame::IdleEvent(event));
            }
            () = lock_timer(lock_deadline) => supervisor.lock_deadline_passed(std::time::Instant::now()),
            Some(()) = logind_lock_requests.recv() => supervisor.lock_requested_by_logind(),
            Some(event) = sleep_events.recv() => match event {
                lock::sleep::SleepEvent::Prepare(locked) => supervisor.lock_before_sleep(locked),
                lock::sleep::SleepEvent::Resume => supervisor.resume_from_sleep(),
            },
            // Other half of the `secure_submit(lock, authenticate)` arm: the only path where
            // Success becomes an unlock order (ADR-0042).
            Some((serial, message)) = pam_events.recv() => supervisor.record_pam_message(serial, message),
            Some(()) = reload_events.recv() => supervisor.begin_reload(),
            Some((generation_id, id)) = process_done.recv() => {
                process::registry::output_closed(&mut supervisor.processes, generation_id, id);
            }
            ((generation_id, id), status) = process::registry::next_exit(&mut supervisor.processes) => {
                process::registry::report_exit(&mut supervisor.processes, &supervisor.registry, generation_id, id, status);
            }
            Some(inbound) = inbound_frames.recv() => {
                let Some(frame) = route_inbound(&mut supervisor, inbound.generation_id, inbound.frame) else { continue };
                // Never the frame itself: a command's arguments or a set value can be a password (#129).
                match &frame {
                    RendererFrame::Command(envelope) => {
                        let shared::CommandParams { capability, action, .. } = &envelope.params;
                        debug!(2; "inbound {capability}.{action} command from generation {}", inbound.generation_id);
                    }
                    frame => debug!(2; "inbound {} frame from generation {}", frame.label(), inbound.generation_id),
                }
                match frame {
                RendererFrame::LockReport(_) => {} // Routed by `route_inbound`.
                RendererFrame::CanLock(can_lock) => supervisor.record_can_lock(can_lock),
                RendererFrame::Command(envelope) => match envelope.params.capability.as_str() {
                    // `process` is addressable but never started, so it is not a roster capability.
                    "process" => supervisor.dispatch_process_command(&envelope).await,
                    name => match Capability::from_name(name) {
                        Some(capability) => supervisor.dispatch_capability_command(capability, &envelope),
                        None => debug!("dropped a command for unknown capability {name}"),
                    },
                },
                RendererFrame::StartCapability { capability } => {
                    // ADR-0070: config read `mantle.<capability>` or named it in `secure_submit`.
                    // Re-entrant because decision 3 makes each generation resend every name; each
                    // arm is a no-op after controller creation.
                    match capability {
                        // Built at boot; starting it registers the agent (ADR-0070 decision 5,
                        // ADR-0114).
                        Capability::Polkit => polkit_agent.register(&connection),
                        capability => supervisor.capabilities.start(capability).await,
                    }
                }
                // ADR-0112: send `mantle set`/`toggle` to the onscreen generation. The Renderer
                // applies or refuses it by name and answers like a call; only this process knows
                // that generation.
                RendererFrame::SetState { id, set } => {
                    send_to_authoritative(&supervisor, &call_routes, id, SupervisorFrame::SetState { id, set });
                }
                // ADR-0197: `mantle call`, to the same generation `SetState` goes to. The id was
                // stamped by the connection that is holding its socket open for the answer.
                RendererFrame::Call(call) => {
                    send_to_authoritative(&supervisor, &call_routes, call.id, SupervisorFrame::Call(call));
                }
                RendererFrame::Inject { id, inject } => {
                    send_to_authoritative(&supervisor, &call_routes, id, SupervisorFrame::Inject { id, inject });
                }
                RendererFrame::ListDeclared { id, declared } => {
                    send_to_authoritative(&supervisor, &call_routes, id, SupervisorFrame::ListDeclared { id, declared });
                }
                // The answer, back to whichever peer is waiting on that id. A refusal here is the
                // caller's deadline expiring rather than a wrong answer, which is the safe way
                // round when a Renderer was replaced mid-call.
                RendererFrame::CallResult(result) => {
                    if let Err(why) = call_routes.answer(inbound.generation_id, result) {
                        warn!("dropped a `mantle call` answer: {why}");
                    }
                }
                RendererFrame::SecureSubmit(submit) => supervisor.route_secure_submit(submit).await,
                }
            },
            else => break,
        }
    }

    let exit_code = supervisor.reap().await;
    // Best effort; `socket::bind` removes a missed stale file on the next boot.
    let _ = std::fs::remove_file(&socket_path);
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_answer_from_a_superseded_generation_still_reaches_its_waiting_caller() {
        // The call went to generation 0, which was superseded before it answered. `CallRoutes`
        // pairs the answer with the generation asked; the stale-frame filter must not pre-empt it.
        let answer = RendererFrame::CallResult(shared::CallResult {
            id: 7,
            outcome: shared::CallOutcome::Returned(serde_json::Value::Null),
        });
        assert!(frame_may_dispatch(&answer, 0, 1));

        // Everything else from a superseded generation is still refused.
        let start = RendererFrame::StartCapability { capability: Capability::Lock };
        assert!(!frame_may_dispatch(&start, 0, 1));
        assert!(frame_may_dispatch(&start, 1, 1));
        assert!(frame_may_dispatch(&start, shared::CONTROL_CLIENT_GENERATION, 1));
    }

    /// A departed generation's `lock()` still locks and its report is checked against the lock it
    /// names; its other lock commands, such as `set_unlock_animation`, are dropped as stale.
    #[tokio::test]
    async fn a_departed_renderer_can_ask_for_a_lock_but_not_change_its_replacements() {
        use crate::capabilities::lock::session::LockPhase;
        use crate::capabilities::test_support::{envelope, private_bus};
        use crate::supervisor::tests::{booted, crash, sent, up};
        let bus = private_bus().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut supervisor, _started, _open) = booted(&bus, dir.path()).await;
        let lock = |action, arguments| RendererFrame::Command(envelope(Capability::Lock, action, arguments));
        let locked = |id| RendererFrame::LockReport(shared::LockReport { id, outcome: shared::LockOutcome::Locked });
        let animation = || lock("set_unlock_animation", vec![serde_json::json!(300)]);
        let _departed = up(&mut supervisor);
        crash(&mut supervisor).await;
        let mut frames = up(&mut supervisor);
        assert!(route_inbound(&mut supervisor, 0, animation()).is_none());
        assert_eq!(supervisor.lock.unlock_animation(), Duration::ZERO);
        assert!(route_inbound(&mut supervisor, 0, lock("lock", Vec::new())).is_none());
        assert_eq!(sent(&mut frames), [(true, 1)]);
        assert!(route_inbound(&mut supervisor, 0, locked(1)).is_none());
        assert!(matches!(supervisor.lock_phase, LockPhase::Acquiring { .. }), "lock 1 is generation 1's");
        assert!(route_inbound(&mut supervisor, 1, locked(1)).is_none());
        assert!(matches!(supervisor.lock_phase, LockPhase::Held { generation: 1, id: 1, .. }));
        assert!(route_inbound(&mut supervisor, 1, animation()).is_some(), "the live one's goes on to dispatch");
    }

    /// The loop's lock timer wakes at the phase's deadline with nothing else happening, and what
    /// was due goes out; with no deadline it never wakes.
    #[tokio::test]
    async fn the_lock_timer_alone_sends_a_release_once_its_window_ends() {
        use crate::capabilities::test_support::{private_bus, within};
        use crate::supervisor::tests::{booted, held, pam_succeeds, sent, up};
        let bus = private_bus().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut supervisor, started, _open) = booted(&bus, dir.path()).await;
        let mut frames = up(&mut supervisor);
        let id = held(&mut supervisor, &mut frames);
        supervisor.lock.set_unlock_animation(Duration::from_millis(50));
        pam_succeeds(&mut supervisor, &started);
        assert_eq!(sent(&mut frames), []);
        within(lock_timer(supervisor.next_lock_deadline())).await;
        supervisor.lock_deadline_passed(std::time::Instant::now());
        assert_eq!(sent(&mut frames), [(false, id)]);
        assert!(tokio::time::timeout(Duration::from_millis(50), lock_timer(None)).await.is_err());
    }

    #[test]
    fn only_the_detach_marker_reads_as_detached() {
        use std::ffi::OsStr;
        assert!(is_detach_marker(Some(OsStr::new("1"))));
        assert!(!is_detach_marker(None));
        assert!(!is_detach_marker(Some(OsStr::new(""))));
    }

    #[test]
    fn a_protocol_mismatch_re_executes_the_installed_mantle_once() {
        use std::os::fd::{AsRawFd, OwnedFd};
        let dir = tempfile::tempdir().unwrap();
        // Not CLOEXEC, like a launcher's flock: the exec must still close it.
        let leaked = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        nix::fcntl::fcntl(&leaked, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty())).unwrap();
        let exe = crate::capabilities::test_support::fake_program(
            dir.path(),
            "mantle",
            &format!(
                r#"(: >&{}) 2>/dev/null && echo leaked; echo "$MANTLE_REEXEC_FROM ${{MANTLE_DETACHED_CHILD:-attached}}"; echo err >&2"#,
                leaked.as_raw_fd()
            ),
        );
        let stdio = |name: &str| -> [OwnedFd; 2] {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            [file.try_clone().unwrap().into(), file.into()]
        };
        let args = || ["mantle", "-c", "/cfg"].map(std::ffi::OsString::from);
        let mismatch = shared::EXIT_PROTOCOL_MISMATCH;
        let command = |code, reexec_from, detached, name| {
            reexec_command(code, Ok(Path::new(&exe)), args(), reexec_from, detached, stdio(name))
        };
        let run = |reexec_from, detached, name| {
            assert!(command(mismatch, reexec_from, detached, name).unwrap().status().unwrap().success());
            std::fs::read_to_string(dir.path().join(name)).unwrap()
        };
        let protocol = shared::PROTOCOL_VERSION;
        // The first exec, and one by a Supervisor whose own exec changed its protocol, both pass on
        // argv, the start's stdio and this protocol.
        assert_eq!(run(None, false, "first"), format!("{protocol} attached\nerr\n"));
        assert_eq!(run(Some(protocol + 1), true, "detached"), format!("{protocol} 1\nerr\n"));
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        assert_eq!(argv, "mantle -c /cfg\nmantle -c /cfg\n");
        // A Supervisor started by one on its own protocol is the installed one already, and every
        // other stop, a `mantle stop` included, stays a stop.
        assert!(command(mismatch, Some(protocol), false, "again").is_none());
        assert!(command(0, None, false, "stop").is_none());
        // `argv[0]` as launched, which a `#!` script cannot see.
        let argv = ["launched-as", "-c", "echo \"$0\""].map(std::ffi::OsString::from);
        let sh = reexec_command(mismatch, Ok(Path::new("/bin/sh")), argv, None, false, stdio("arg0"));
        assert!(sh.unwrap().status().unwrap().success());
        assert_eq!(std::fs::read_to_string(dir.path().join("arg0")).unwrap(), "launched-as\n");
    }

    #[test]
    fn a_detached_shell_runs_in_its_own_scope_only_under_a_user_manager() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new("/usr/bin/mantle");
        let program = |command: std::process::Command| {
            let args: Vec<_> = command.get_args().map(|arg| arg.to_owned()).collect();
            (command.get_program().to_owned(), args)
        };
        assert_eq!(program(in_own_scope(exe, None)), (exe.into(), vec![]));
        assert_eq!(program(in_own_scope(exe, Some(dir.path().into()))), (exe.into(), vec![]));
        std::fs::create_dir(dir.path().join("systemd")).unwrap();
        std::fs::write(dir.path().join("systemd/private"), "").unwrap();
        let scoped = ["--user", "--scope", "--quiet", "--collect", "--", "/usr/bin/mantle"].map(Into::into);
        assert_eq!(program(in_own_scope(exe, Some(dir.path().into()))), ("systemd-run".into(), scoped.to_vec()));
    }

    #[test]
    fn a_detached_child_does_not_inherit_a_leaked_fd() {
        use std::os::fd::AsRawFd;
        let leaked = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        let fd = leaked.as_raw_fd();
        nix::fcntl::fcntl(&leaked, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty())).unwrap();
        let writes_to_leaked = |detach: bool| {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", &format!("echo x >&{fd}")]).stderr(std::process::Stdio::null());
            if detach {
                new_session_without_inherited_fds(&mut command);
            }
            command.status().unwrap().success()
        };
        assert!(writes_to_leaked(false), "the fd must leak without the fix, or this proves nothing");
        assert!(!writes_to_leaked(true));
    }
}
