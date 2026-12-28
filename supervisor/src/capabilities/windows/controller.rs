//! [`WindowsController`]: `mantle.windows` state owner, write actions, and the compositor-neutral
//! reduction. Backends build [`WindowEntry`] directly; [`StatePublisher::publish`] only sorts.

use shared::state::windows::native_id;
pub use shared::state::windows::{WindowEntry, WindowsState};

use std::sync::{Arc, Mutex, MutexGuard};

use shared::debug;
use tokio::sync::mpsc::UnboundedSender;

use crate::capabilities::publish;

use crate::compositor::{Compositor, CompositorKind, backend_or_unsupported};

use super::wlr;

/// Reduces, drops equal updates, stores, and wakes `main.rs`.
pub struct StatePublisher {
    state: Arc<Mutex<WindowsState>>,
    events: UnboundedSender<()>,
    source: &'static str,
}

impl StatePublisher {
    pub fn new(state: Arc<Mutex<WindowsState>>, events: UnboundedSender<()>, source: &'static str) -> Self {
        Self { state, events, source }
    }

    /// `false` once no one listens, so a reader loop that owns no other publisher can stop.
    pub fn publish(&mut self, mut windows: Vec<WindowEntry>) -> bool {
        windows.sort_by(|a, b| workspace_order(a).cmp(&workspace_order(b)));
        let current = WindowsState { source: self.source.to_string(), windows };
        publish(&self.state, &self.events, current)
    }
}

/// Numeric, so "10" follows "2"; the cast puts the negative ids Hyprland gave named workspaces before
/// 0.57 after every number. Its `name:` ids since follow by id, then every other window.
fn workspace_order(window: &WindowEntry) -> (u8, u64, &str) {
    let id = window.workspace_id.as_deref().unwrap_or_default();
    match id.parse::<i64>() {
        Ok(number) => (0, number as u64, ""),
        Err(_) if id.starts_with("name:") => (1, 0, id),
        Err(_) => (2, 0, ""),
    }
}

/// `Compositor` shares its state with `workspaces`; `Wlr` owns its own Wayland connection.
enum Backend {
    Compositor(&'static dyn Compositor),
    Wlr(wlr::Handle),
}

/// No `Clone`: `Wlr` owns a dedicated Wayland connection and dispatch thread, like `idle`.
pub struct WindowsController {
    state: Arc<Mutex<WindowsState>>,
    backend: Backend,
}

impl WindowsController {
    /// `state`/`compositor` come from the shared compositor reader; without one, this tries
    /// `zwlr_foreign_toplevel_manager_v1` on its own connection before giving up.
    ///
    /// A reader that was already running wrote `state` and signalled before this controller
    /// existed to catch it, so a non-default `state` here needs its own signal: otherwise this
    /// generation reads `nil` until the next real window event.
    pub async fn new(
        state: Arc<Mutex<WindowsState>>,
        compositor: Option<CompositorKind>,
        events: UnboundedSender<()>,
    ) -> Self {
        let controller = match compositor {
            Some(kind) => Self { state, backend: Backend::Compositor(kind.backend()) },
            None => match wlr::connect(events.clone(), Arc::clone(&state)).await {
                Some(handle) => Self { state, backend: Backend::Wlr(handle) },
                None => Self { state, backend: Backend::Compositor(backend_or_unsupported(None, "window")) },
            },
        };
        if *controller.snapshot() != WindowsState::default() {
            let _ = events.send(());
        }
        controller
    }

    /// The state under its lock: a push serializes it in place instead of cloning it.
    pub fn snapshot(&self) -> MutexGuard<'_, WindowsState> {
        self.state.lock().expect("windows state mutex poisoned")
    }

    /// `read`'s last published value for `id`; a toggle-only compositor writes only on a real change.
    /// By the native half, as the compositor finds the window it writes to.
    fn current(&self, id: &str, read: impl Fn(&WindowEntry) -> Option<bool>) -> Option<bool> {
        let state = self.state.lock().expect("windows state mutex poisoned");
        state.windows.iter().find(|window| native_id(&window.id) == native_id(id)).and_then(read)
    }

    pub fn focus(&self, id: &str) {
        match &self.backend {
            Backend::Compositor(compositor) => compositor.focus_window(id),
            Backend::Wlr(handle) => wlr::activate(handle, id),
        }
    }

    pub fn close(&self, id: &str) {
        match &self.backend {
            Backend::Compositor(compositor) => compositor.close_window(id),
            Backend::Wlr(handle) => wlr::close(handle, id),
        }
    }

    pub fn set_fullscreen(&self, id: &str, fullscreen: bool) {
        match &self.backend {
            Backend::Compositor(compositor) => {
                compositor.set_fullscreen(id, fullscreen, self.current(id, |w| w.fullscreen))
            }
            Backend::Wlr(handle) => wlr::set_fullscreen(handle, id, fullscreen),
        }
    }

    pub fn set_minimized(&self, id: &str, minimized: bool) {
        match &self.backend {
            Backend::Wlr(handle) => wlr::set_minimized(handle, id, minimized),
            Backend::Compositor(_) => {
                debug!("set_minimized({id:?}, {minimized}) called but this backend has no minimize concept; ignored")
            }
        }
    }

    pub fn set_maximized(&self, id: &str, maximized: bool) {
        match &self.backend {
            Backend::Compositor(compositor) => {
                compositor.set_maximized(id, maximized, self.current(id, |w| w.maximized))
            }
            Backend::Wlr(handle) => wlr::set_maximized(handle, id, maximized),
        }
    }

    pub fn move_to_workspace(&self, id: &str, workspace_id: &str) {
        match &self.backend {
            Backend::Compositor(compositor) => compositor.move_window(id, workspace_id),
            Backend::Wlr(_) => debug!("move_to_workspace({id:?}, {workspace_id}) called on wlr backend; ignored"),
        }
    }

    pub fn move_to_index(&self, id: &str, index: usize) {
        match &self.backend {
            Backend::Compositor(compositor) => compositor.move_window_to_index(id, index),
            Backend::Wlr(_) => debug!("move_to_index({id:?}, {index}) called on wlr backend; ignored"),
        }
    }

    pub fn set_floating(&self, id: &str, floating: bool) {
        match &self.backend {
            Backend::Compositor(compositor) => compositor.set_floating(id, floating),
            Backend::Wlr(_) => debug!("set_floating({id:?}, {floating}) called on wlr backend; ignored"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::dispatcher;
    use crate::compositor::test_support::Recorder;

    fn entry(id: &str, workspace_id: Option<i64>) -> WindowEntry {
        WindowEntry {
            id: id.to_string(),
            workspace_id: workspace_id.map(|id| id.to_string()),
            ..WindowEntry::default()
        }
    }

    fn publisher() -> (StatePublisher, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (StatePublisher::new(Arc::new(Mutex::new(WindowsState::default())), tx, "niri"), rx)
    }

    #[test]
    fn publish_orders_by_workspace_and_keeps_each_backends_own_order_within_one() {
        let (mut publisher, _rx) = publisher();
        let named = |id, workspace: &str| WindowEntry { workspace_id: Some(workspace.to_string()), ..entry(id, None) };
        let entries = [
            named("9", "name:mail"),
            entry("4", None),
            named("7", "name:chat"),
            named("10", "name:mail"),
            entry("6", Some(-1337)),
            entry("5", Some(10)),
            entry("3", Some(2)),
            entry("1", Some(1)),
            entry("2", Some(1)),
        ];

        publisher.publish(entries.to_vec());

        let state = publisher.state.lock().unwrap().clone();
        assert_eq!(
            state.windows.iter().map(|window| window.id.as_str()).collect::<Vec<_>>(),
            ["1", "2", "3", "5", "6", "7", "9", "10", "4"],
            "input order within a workspace, 10 after 2, named workspaces after the numbers and apart, none last"
        );
    }

    #[tokio::test]
    async fn new_sends_a_catch_up_signal_only_when_the_shared_state_is_already_populated() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(WindowsState { source: "niri".to_string(), windows: vec![entry("1", None)] }));

        let _controller = WindowsController::new(state, Some(CompositorKind::Niri), tx).await;

        assert!(matches!(rx.try_recv(), Ok(())));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _controller =
            WindowsController::new(Arc::new(Mutex::new(WindowsState::default())), Some(CompositorKind::Niri), tx).await;
        assert!(rx.try_recv().is_err(), "nothing to catch up on while the state is still default");
    }

    /// Built from parts: `new` without a compositor reaches the host's Wayland socket.
    #[test]
    fn dispatch_routes_each_action_to_the_compositor_with_that_windows_published_state() {
        let recorder: &'static Recorder = Box::leak(Box::default());
        // Opposite flags on the two windows, and each request the opposite of its `current`, so a
        // swapped field, a wrong window or a dropped argument changes the record.
        let five = WindowEntry { fullscreen: Some(false), maximized: Some(true), ..entry("5", None) };
        let six = WindowEntry { fullscreen: Some(true), maximized: Some(false), ..entry("6", None) };
        let seven = WindowEntry { fullscreen: Some(true), ..entry("7:7f3a", None) };
        let state = Arc::new(Mutex::new(WindowsState { source: "niri".to_string(), windows: vec![five, six, seven] }));
        let controller = WindowsController { state, backend: Backend::Compositor(recorder) };
        let dispatch = dispatcher(shared::Capability::Windows, super::super::dispatch, &controller);

        dispatch("focus", vec!["5".into()]);
        dispatch("focus", vec!["".into()]);
        dispatch("close", vec!["6".into()]);
        dispatch("close", vec![]);
        dispatch("set_fullscreen", vec!["5".into(), true.into()]);
        dispatch("set_fullscreen", vec!["5".into(), "yes".into()]);
        // A compositor takes the native half alone, so its state must be found by it too.
        for id in ["7", "7:", "7:7f3a"] {
            dispatch("set_fullscreen", vec![id.into(), true.into()]);
        }
        dispatch("set_maximized", vec!["5".into(), false.into()]);
        // The compositor gets an id no window has published, with nothing to toggle from.
        dispatch("set_maximized", vec!["9".into(), true.into()]);
        // No compositor here can minimize: logged and dropped.
        dispatch("set_minimized", vec!["5".into(), true.into()]);
        dispatch("move_to_workspace", vec!["6".into(), "2".into()]);
        dispatch("move_to_index", vec!["6".into(), 3.into()]);
        dispatch("move_to_index", vec!["6".into(), (-1).into()]);
        dispatch("set_floating", vec!["5".into(), true.into()]);
        dispatch("set_floating", vec!["5".into(), false.into()]);
        dispatch("set_floating", vec!["".into(), true.into()]);
        dispatch("nonsense", vec!["5".into()]);

        assert_eq!(
            *recorder.0.lock().unwrap(),
            [
                "focus_window 5",
                "close_window 6",
                "set_fullscreen 5 true Some(false)",
                "set_fullscreen 7 true Some(true)",
                "set_fullscreen 7: true Some(true)",
                "set_fullscreen 7:7f3a true Some(true)",
                "set_maximized 5 false Some(true)",
                "set_maximized 9 true None",
                "move_window 6 2",
                "move_window_to_index 6 3",
                "set_floating 5 true",
                "set_floating 5 false",
            ]
        );
    }

    /// Each wlr action as the request its toplevel puts on the wire, both polarities per setter.
    #[test]
    fn dispatch_sends_each_action_as_its_wlr_toplevel_request() {
        let (handle, mut sent) = super::super::wlr::tests::wired();
        let controller = WindowsController { state: Arc::default(), backend: Backend::Wlr(handle) };
        let dispatch = dispatcher(shared::Capability::Windows, super::super::dispatch, &controller);

        dispatch("focus", vec!["5".into()]);
        dispatch("close", vec!["6".into()]);
        dispatch("set_fullscreen", vec!["5".into(), true.into()]);
        dispatch("set_fullscreen", vec!["6".into(), false.into()]);
        dispatch("set_minimized", vec!["6".into(), true.into()]);
        dispatch("set_minimized", vec!["5".into(), false.into()]);
        dispatch("set_maximized", vec!["5".into(), true.into()]);
        // No window "9": dropped, not sent to another toplevel.
        dispatch("set_maximized", vec!["9".into(), true.into()]);
        dispatch("set_maximized", vec!["5".into(), "yes".into()]);
        // wlr has no workspaces, columns or floating state: logged and dropped.
        dispatch("move_to_workspace", vec!["6".into(), "2".into()]);
        dispatch("move_to_index", vec!["6".into(), 1.into()]);
        dispatch("set_floating", vec!["6".into(), true.into()]);
        dispatch("set_maximized", vec!["6".into(), false.into()]);

        assert_eq!(
            sent(),
            [
                "activate 5",
                "close 6",
                "set_fullscreen 5",
                "unset_fullscreen 6",
                "set_minimized 6",
                "unset_minimized 5",
                "set_maximized 5",
                "unset_maximized 6",
            ]
        );
    }
}
