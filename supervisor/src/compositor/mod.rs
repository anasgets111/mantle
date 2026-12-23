//! Which compositor this session is running, the probe that answers it, and the one trait every
//! compositor implements.
//!
//! Compositor identity belongs to the session, not a capability. Each compositor module owns its
//! IPC, its event reader (feeding `workspaces`, `windows` and `keyboard` from one stream), its
//! layout parsing and its writes; [`CompositorKind::backend`] is the one dispatch point. The
//! trait is stateless: a write opens a fresh connection, and anything a toggle needs (a window's
//! current fullscreen state) arrives as an argument. ADR-0355 supersedes ADR-0056 decision 1.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shared::{debug, warn};

use crate::capabilities::keyboard::controller::LayoutSink;
use crate::capabilities::outputs::{Change, Head, Outcome};
use crate::capabilities::windows::controller::{StatePublisher as WindowsPublisher, WindowEntry};
use crate::capabilities::workspaces::controller::{FocusedWindow, StatePublisher};
use crate::capabilities::{STABLE, next_delay};

mod hyprland;
mod mango;
mod niri;
mod sway;
#[cfg(test)]
pub(crate) mod test_support;

/// A compositor implemented here, narrower than "a compositor that exists". Other sessions yield
/// [`detect_compositor`]'s `None`; dependent capabilities degrade rather than guess (ADR-0056).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositorKind {
    Hyprland,
    Niri,
    Sway,
    Mango,
}

impl CompositorKind {
    /// Lowercase payload name (`mantle.workspaces.compositor`, ADR-0119), so config can choose
    /// display policy without detecting the compositor again.
    pub fn name(self) -> &'static str {
        match self {
            CompositorKind::Hyprland => "hyprland",
            CompositorKind::Niri => "niri",
            CompositorKind::Sway => "sway",
            CompositorKind::Mango => "mango",
        }
    }

    pub fn backend(self) -> &'static dyn Compositor {
        match self {
            CompositorKind::Hyprland => &hyprland::Hyprland,
            CompositorKind::Niri => &niri::Niri,
            CompositorKind::Sway => &sway::Sway,
            CompositorKind::Mango => &mango::Mango,
        }
    }
}

/// Rung after the compositor re-read its config, which may have reset every screen. Silent until
/// `outputs` answers it.
#[derive(Clone, Default)]
pub struct ReloadBell(std::sync::Arc<std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>>);

impl ReloadBell {
    pub fn answer(&self, on_ring: impl Fn() + Send + Sync + 'static) {
        let _ = self.0.set(Box::new(on_ring));
    }

    fn ring(&self) {
        if let Some(on_ring) = self.0.get() {
            on_ring();
        }
    }
}

/// Everything a compositor's one reader thread feeds.
pub struct Sinks {
    pub workspaces: StatePublisher,
    pub windows: WindowsPublisher,
    pub keyboard: LayoutSink,
    pub reloads: ReloadBell,
}

/// What a session's capabilities ask of its compositor. The defaults log a feature the compositor
/// lacks; a write that cannot apply is dropped, never an error.
pub trait Compositor: Sync {
    /// Starts the one reader thread that feeds `workspaces`, `windows` and `keyboard`'s layout.
    fn spawn_reader(&self, sinks: Sinks);
    /// Whether [`ReloadBell`] rings.
    fn announces_reload(&self) -> bool {
        false
    }
    /// The screens, where wlr-output-management does not tell all; blocks for one IPC round trip.
    fn read_outputs(&self) -> Option<std::io::Result<Vec<Head>>> {
        None
    }
    /// Blanks or lights every screen with one command. `false` leaves it to each screen's own switch.
    fn power_outputs(&self, _on: bool) -> bool {
        false
    }
    /// Changes `heads`' settings over IPC, then calls `done`. `false` leaves it to wlr-output-management.
    fn apply_outputs(&self, _heads: &[Head], _changes: &[(String, Change)], _done: OutputsDone) -> bool {
        false
    }
    fn focus_workspace(&self, id: &str);
    fn toggle_special(&self, name: &str) {
        unsupported(format_args!("toggle_special({name:?})"))
    }
    fn focus_window(&self, id: &str);
    fn close_window(&self, id: &str);
    /// `current` is the last published state; a compositor that only toggles writes on a change.
    fn set_fullscreen(&self, id: &str, fullscreen: bool, _current: Option<bool>) {
        unsupported(format_args!("set_fullscreen({id:?}, {fullscreen})"))
    }
    fn set_maximized(&self, id: &str, maximized: bool, _current: Option<bool>) {
        unsupported(format_args!("set_maximized({id:?}, {maximized})"))
    }
    fn move_window(&self, id: &str, workspace_id: &str) {
        unsupported(format_args!("move_window({id:?}, {workspace_id:?})"))
    }
    fn move_window_to_index(&self, id: &str, index: usize) {
        unsupported(format_args!("move_window_to_index({id:?}, {index})"))
    }
    /// A no-op when the window already is; a toggle-only compositor reads the live state first.
    fn set_floating(&self, id: &str, floating: bool) {
        unsupported(format_args!("set_floating({id:?}, {floating})"))
    }
    fn move_workspace_to_index(&self, id: &str, index: usize) {
        unsupported(format_args!("move_workspace_to_index({id:?}, {index})"))
    }
    fn set_overview(&self, open: bool) {
        unsupported(format_args!("set_overview({open})"))
    }
    fn switch_layout(&self, index: usize) {
        unsupported(format_args!("switch_layout({index})"))
    }
}

/// Hears what became of one [`Compositor::apply_outputs`].
pub type OutputsDone = Box<dyn FnOnce(Outcome) + Send>;

fn unsupported(call: std::fmt::Arguments) {
    debug!("{call} is not supported by this session's compositor; ignored")
}

/// Stands in when [`detect_compositor`] finds none: no reader, every write logged and dropped.
struct Unsupported;

impl Compositor for Unsupported {
    fn spawn_reader(&self, _: Sinks) {}
    fn focus_workspace(&self, id: &str) {
        unsupported(format_args!("focus_workspace({id:?})"))
    }
    fn focus_window(&self, id: &str) {
        unsupported(format_args!("focus_window({id:?})"))
    }
    fn close_window(&self, id: &str) {
        unsupported(format_args!("close_window({id:?})"))
    }
}

/// Whether a toggle-only compositor must act: `current` is the last published state, unknown
/// reads as off.
fn toggle_needed(current: Option<bool>, want: bool) -> bool {
    current.unwrap_or(false) != want
}

/// Env vars each compositor sets for every process in its session, in probe order.
///
/// A table, so precedence is explicit. Order breaks ties if two vars are set; that case is unlikely
/// and harmless because real sessions run one compositor.
///
/// Entries are vars set *because the compositor is running*. `$XDG_CURRENT_DESKTOP` is only a name
/// written by the launcher and remains set if the compositor never starts. It is useful to report
/// via [`backend_or_unsupported`], not to dispatch on.
const PROBES: &[(CompositorKind, &str)] = &[
    (CompositorKind::Hyprland, "HYPRLAND_INSTANCE_SIGNATURE"),
    (CompositorKind::Niri, "NIRI_SOCKET"),
    (CompositorKind::Sway, "SWAYSOCK"),
    (CompositorKind::Mango, "MANGO_INSTANCE_SIGNATURE"),
];

/// The first [`PROBES`] entry whose var this session has set, or `None` for a compositor with no
/// implementor here.
pub fn detect_compositor() -> Option<CompositorKind> {
    PROBES.iter().find(|(_, var)| std::env::var_os(var).is_some()).map(|(kind, _)| *kind)
}

/// What tells this compositor process from one before or after it: its socket path or signature, each
/// of which holds its pid. ponytail: an unknown compositor has only its display name, which the next one
/// may reuse.
pub fn instance() -> String {
    let own = PROBES.iter().find_map(|(_, var)| std::env::var_os(var));
    own.or_else(|| std::env::var_os("WAYLAND_DISPLAY")).unwrap_or_default().to_string_lossy().into_owned()
}

/// `compositor`'s backend, or [`Unsupported`] after logging that `what` reporting is off.
///
/// The log names `$XDG_CURRENT_DESKTOP` if set, because "this session is river, which has no
/// implementor" is actionable. This is not a second detection path; an unrecognised name still
/// yields no implementor.
pub fn backend_or_unsupported(compositor: Option<CompositorKind>, what: &str) -> &'static dyn Compositor {
    if let Some(kind) = compositor {
        return kind.backend();
    }
    match session_desktop() {
        Some(desktop) => debug!("this session is {desktop}, which has no implementor; {what} reporting disabled"),
        None => debug!("no supported compositor was detected; {what} reporting disabled"),
    }
    &Unsupported
}

/// Shorter in tests, which wait it out against a socket that never answers.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 2000 });

/// `var`'s socket path, or `None` when unset or empty.
fn socket_var(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// A connection whose reads and writes give up after [`REQUEST_TIMEOUT`], so a stalled compositor
/// cannot wedge a reader or [`run_in_order`]'s thread.
fn connect(path: &Path) -> std::io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    Ok(stream)
}

fn focused_window(windows: &[WindowEntry]) -> Option<FocusedWindow> {
    windows.iter().find(|window| window.focused).map(|window| FocusedWindow {
        title: window.title.clone(),
        app_id: window.app_id.clone(),
        floating: window.floating.unwrap_or(false),
        fullscreen: window.fullscreen,
    })
}

/// A client's process id as a compositor reports it; some use `0` or `-1` for unknown.
fn client_pid(pid: i64) -> Option<u32> {
    u32::try_from(pid).ok().filter(|pid| *pid > 0)
}

/// Runs `job` after every earlier one on a single shared thread, so rapid write actions reach the
/// compositor in the order they were sent. Each job blocks for a few IPC round trips at most.
pub fn run_in_order(job: impl FnOnce() + Send + 'static) {
    type Job = Box<dyn FnOnce() + Send>;
    /// Not generic: inlined, each caller's `job` type compiles the queue and its thread again.
    fn queue() -> &'static std::sync::mpsc::Sender<Job> {
        static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<Job>> = std::sync::OnceLock::new();
        QUEUE.get_or_init(|| {
            let (queue, jobs) = std::sync::mpsc::channel::<Job>();
            std::thread::spawn(move || jobs.into_iter().for_each(|job| job()));
            queue
        })
    }
    let _ = queue().send(Box::new(job));
}

/// Whether a connector name can go into a compositor command as it is: no compositor needs more than
/// this, and a virtual screen can be named anything.
fn plain_connector(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Why a compositor reader's `follow` stopped.
#[derive(Debug, PartialEq)]
enum End {
    /// The stream ended or its state desynced; the published state is cleared and a fresh stream's
    /// replay rebuilds every part.
    Lost,
    /// Nobody listens to either publisher.
    Unwanted,
}

/// Clears both published states after a lost stream; [`End::Unwanted`] once nobody listens.
fn lost(sinks: &mut Sinks, overview_open: Option<bool>) -> End {
    let workspaces_alive = sinks.workspaces.publish(&[], None, None, overview_open);
    let windows_alive = sinks.windows.publish(Vec::new());
    if workspaces_alive || windows_alive { End::Lost } else { End::Unwanted }
}

/// Connects, runs `follow`, and reconnects after each loss, backing off by [`next_delay`] like the
/// audio mixer, until it reports [`End::Unwanted`]. The first connect retries too. `first_delay`
/// is a parameter for tests.
/// ponytail: a compositor that never comes up keeps one thread retrying every 30 s until exit; stop once the publishers are gone.
fn keep_following<S>(
    compositor: &str,
    first_delay: Duration,
    mut connect: impl FnMut() -> std::io::Result<S>,
    mut follow: impl FnMut(S) -> End,
) {
    let mut delay = first_delay;
    loop {
        let mut failures = 0;
        let stream = loop {
            match connect() {
                Ok(stream) => break stream,
                Err(err) if failures == 0 => warn!("cannot reach {compositor} ({err}); retrying"),
                Err(err) => debug!("cannot reach {compositor} ({err}); retrying in {delay:?}"),
            }
            failures += 1;
            std::thread::sleep(delay);
            delay = next_delay(delay);
        };
        let started = std::time::Instant::now();
        if follow(stream) == End::Unwanted {
            return;
        }
        if started.elapsed() >= STABLE {
            delay = first_delay;
        }
        std::thread::sleep(delay);
        delay = next_delay(delay);
    }
}

fn session_desktop() -> Option<String> {
    let value = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
    desktop_name(&value).map(str::to_string)
}

/// `$XDG_CURRENT_DESKTOP`'s first entry. The spec orders its colon-separated list most to least
/// specific, so `"niri:wlroots"` names niri. Separate from [`session_desktop`] to test parsing
/// without writing a process-global env var from a test thread.
fn desktop_name(value: &str) -> Option<&str> {
    let first = value.split(':').next()?.trim();
    (!first.is_empty()).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_first_connect_and_a_lost_stream_both_retry_until_nobody_listens() {
        let (mut connects, mut follows) = (0, 0);
        keep_following(
            "niri",
            Duration::ZERO,
            || {
                connects += 1;
                if connects == 1 { Err(std::io::ErrorKind::NotFound.into()) } else { Ok(connects) }
            },
            |_| {
                follows += 1;
                if follows < 3 { End::Lost } else { End::Unwanted }
            },
        );

        assert_eq!((follows, connects), (3, 4), "the first connect failed once and was retried");
    }

    #[test]
    #[ignore = "run by a_write_no_compositor_supports_is_logged_and_dropped"]
    fn unsupported_writes_child() {
        test_support::writes_child(|| Unsupported.set_floating("7", true));
    }

    /// `set_floating`'s trait default, which every backend here overrides.
    #[test]
    fn a_write_no_compositor_supports_is_logged_and_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (requests, _) = test_support::run_writes(
            "compositor::tests::unsupported_writes_child",
            &dir.path().join("unused.sock"),
            &[],
            test_support::read_line,
            |_| Vec::new(),
            &[r#"set_floating("7", true) is not supported"#],
        );
        assert!(requests.is_empty());
    }

    #[test]
    fn a_client_pid_that_is_not_positive_is_unknown() {
        assert_eq!([-1, 0, 1, 4242, 1 << 32].map(client_pid), [None, None, Some(1), Some(4242), None]);
    }

    #[test]
    fn a_request_gives_up_on_a_socket_that_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("silent.sock");
        let _silent = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let started = std::time::Instant::now();
        let hypr = hyprland::hyprland_request(&path, "j/clients").unwrap_err();
        let niri = niri::niri_request(&path, &niri_ipc::Request::Version).unwrap_err();

        assert_eq!([hypr.kind(), niri.kind()], [std::io::ErrorKind::WouldBlock; 2]);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
