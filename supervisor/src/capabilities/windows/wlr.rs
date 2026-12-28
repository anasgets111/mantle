//! `windows`' fallback for compositors with no `crate::compositor` module:
//! `zwlr_foreign_toplevel_management_v1` on its own dedicated Wayland connection, hand-dispatched
//! like `idle::notify`. `id` is this connection's own creation-order counter: the protocol names no
//! capture id, so `capture` cannot take it.
//!
//! ponytail: outputs are bound once at connect time; a monitor hotplugged afterward reports no
//! name for windows that later enter it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::{debug, error};
use tokio::sync::mpsc::UnboundedSender;
use wayland_client::globals::{BindError, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
    self, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
    self, ZwlrForeignToplevelManagerV1,
};

use super::controller::{StatePublisher, WindowEntry, WindowsState};

/// Bound for connection setup, like `idle::notify`'s `IDLE_NOTIFY_SETUP_TIMEOUT`.
const WLR_SETUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Live connection: the seat `activate` requires, and the id-to-handle table writes look up.
pub struct Wlr {
    connection: Connection,
    seat: WlSeat,
    handles: Arc<Mutex<HashMap<String, ZwlrForeignToplevelHandleV1>>>,
}

pub type Handle = Arc<Wlr>;

/// The prefix keeps the counter from ever reading as one of niri's ids, which are numbers.
fn window_id(counter: u64) -> String {
    shared::state::windows::join_id(format_args!("wlr{counter}"), None)
}

/// Establishes the dedicated connection, binds `zwlr_foreign_toplevel_manager_v1` if advertised,
/// and spawns its dispatch thread. `None` when the global is absent (this compositor has no
/// implementor here) or the connection fails.
pub async fn connect(events: UnboundedSender<()>, state: Arc<Mutex<WindowsState>>) -> Option<Handle> {
    let publisher = StatePublisher::new(Arc::clone(&state), events, "wlr_foreign_toplevel");
    let publisher = Arc::new(Mutex::new(Some(publisher)));
    let setup = tokio::task::spawn_blocking({
        let publisher = Arc::clone(&publisher);
        move || connect_blocking(publisher)
    });
    match tokio::time::timeout(WLR_SETUP_TIMEOUT, setup).await {
        Ok(Ok(handle)) => handle,
        Ok(Err(err)) => {
            error!("wlr-foreign-toplevel connection setup task panicked: {err}");
            None
        }
        Err(_) => {
            // The setup thread still runs. Without a publisher it lists no window whose actions would
            // reach nothing, and ends at its next event.
            *publisher.lock().expect("wlr publisher mutex poisoned") = None;
            *state.lock().expect("windows state mutex poisoned") = WindowsState::default();
            error!(
                "dedicated Wayland connection setup did not complete within {WLR_SETUP_TIMEOUT:?} \
                 (possible compositor stall); window reporting disabled for this run"
            );
            None
        }
    }
}

/// Dispatch target for the separate connection, keyed by this connection's own id counter.
struct ThreadState {
    outputs: HashMap<wayland_client::backend::ObjectId, String>,
    rows: std::collections::BTreeMap<u64, WindowEntry>,
    /// Outputs each toplevel sits on, oldest first; `row.output` names the first.
    entered_outputs: HashMap<u64, Vec<wayland_client::backend::ObjectId>>,
    handle_ids: HashMap<ZwlrForeignToplevelHandleV1, u64>,
    handles: Arc<Mutex<HashMap<String, ZwlrForeignToplevelHandleV1>>>,
    next_id: u64,
    /// `None` once [`connect`] gave up on this connection.
    publisher: Arc<Mutex<Option<StatePublisher>>>,
    /// `false` once a publish found no listener, ending the dispatch thread.
    listening: bool,
}

impl ThreadState {
    fn publish(&mut self) {
        let mut publisher = self.publisher.lock().expect("wlr publisher mutex poisoned");
        self.listening = publisher.as_mut().is_some_and(|to| to.publish(self.rows.values().cloned().collect()));
    }

    /// Dispatch ended: drop the windows no compositor will update again.
    fn retire(&mut self) {
        self.rows.clear();
        self.publish();
    }
}

/// Required by [`registry_queue_init`]; a hotplugged output is not tracked (see the module doc).
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ThreadState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(ThreadState: ignore WlSeat);

impl Dispatch<WlOutput, ()> for ThreadState {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.insert(proxy.id(), name);
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for ThreadState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event else { return };
        let id = state.next_id;
        state.next_id += 1;
        state.handle_ids.insert(toplevel.clone(), id);
        state.handles.lock().expect("wlr handles mutex poisoned").insert(window_id(id), toplevel);
        state.rows.insert(
            id,
            WindowEntry {
                id: window_id(id),
                title: String::new(),
                app_id: String::new(),
                workspace_id: None,
                output: None,
                focused: false,
                floating: None,
                fullscreen: Some(false),
                minimized: Some(false),
                maximized: Some(false),
                column: None,
                tile: None,
                pid: None,
                urgent: false,
            },
        );
    }

    wayland_client::event_created_child!(ThreadState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

/// `state`/`done`/`closed` carry the wire-mandated "atomic batch" contract: accumulate on every
/// other event, publish once `done` says the batch is complete.
impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for ThreadState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        let Some(&id) = state.handle_ids.get(proxy) else { return };
        // Added and removed with its handle.
        let Some(row) = state.rows.get_mut(&id) else { return };
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => row.title = title,
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => row.app_id = app_id,
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output } => {
                state.entered_outputs.entry(id).or_default().push(output.id());
                if row.output.is_none() {
                    // First output wins: `WindowEntry.output` is one connector, not a list.
                    row.output = state.outputs.get(&output.id()).cloned();
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output } => {
                if let Some(entered) = state.entered_outputs.get_mut(&id) {
                    entered.retain(|entry| *entry != output.id());
                }
                let still_entered = state.entered_outputs.get(&id).and_then(|entered| entered.first());
                row.output = still_entered.and_then(|output_id| state.outputs.get(output_id)).cloned();
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: bits } => {
                let (words, _) = bits.as_chunks::<4>();
                let flags: Vec<u32> = words.iter().copied().map(u32::from_ne_bytes).collect();
                let has = |wanted: zwlr_foreign_toplevel_handle_v1::State| flags.contains(&(wanted as u32));
                row.focused = has(zwlr_foreign_toplevel_handle_v1::State::Activated);
                row.maximized = Some(has(zwlr_foreign_toplevel_handle_v1::State::Maximized));
                row.minimized = Some(has(zwlr_foreign_toplevel_handle_v1::State::Minimized));
                row.fullscreen = Some(has(zwlr_foreign_toplevel_handle_v1::State::Fullscreen));
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => state.publish(),
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                state.rows.remove(&id);
                state.entered_outputs.remove(&id);
                state.handle_ids.remove(proxy);
                state.handles.lock().expect("wlr handles mutex poisoned").remove(&window_id(id));
                proxy.destroy();
                state.publish();
            }
            _ => {}
        }
    }
}

fn connect_blocking(publisher: Arc<Mutex<Option<StatePublisher>>>) -> Option<Handle> {
    let connection = Connection::connect_to_env()
        .inspect_err(|err| error!("failed to connect to the Wayland display for window reporting: {err}"))
        .ok()?;
    connect_on(connection, publisher)
}

fn connect_on(connection: Connection, publisher: Arc<Mutex<Option<StatePublisher>>>) -> Option<Handle> {
    let (globals, mut event_queue) = registry_queue_init::<ThreadState>(&connection)
        .inspect_err(|err| error!("failed to read the Wayland registry for window reporting: {err}"))
        .ok()?;
    let qh = event_queue.handle();

    let _manager: ZwlrForeignToplevelManagerV1 = match globals.bind(&qh, 1..=3, ()) {
        Ok(manager) => manager,
        Err(BindError::NotPresent) => {
            debug!("zwlr_foreign_toplevel_manager_v1 is not advertised; window reporting disabled for this run");
            return None;
        }
        Err(err) => {
            error!("failed to bind zwlr_foreign_toplevel_manager_v1: {err}");
            return None;
        }
    };
    let seat: WlSeat = globals
        .bind(&qh, 1..=1, ())
        .inspect_err(|err| error!("failed to bind wl_seat for window reporting: {err}"))
        .ok()?;
    for global in globals.contents().clone_list().into_iter().filter(|global| global.interface == "wl_output") {
        let _: WlOutput = globals.registry().bind(global.name, global.version.min(4), &qh, ());
    }

    let handles = Arc::new(Mutex::new(HashMap::new()));
    let mut thread_state = ThreadState {
        outputs: HashMap::new(),
        rows: std::collections::BTreeMap::new(),
        entered_outputs: HashMap::new(),
        handle_ids: HashMap::new(),
        handles: Arc::clone(&handles),
        next_id: 0,
        publisher,
        listening: true,
    };
    // Output names arrive before any toplevel does, so the first `output_enter` can resolve one.
    event_queue
        .roundtrip(&mut thread_state)
        .inspect_err(|err| error!("the Wayland roundtrip for window reporting failed: {err}"))
        .ok()?;
    // With no window open nothing else publishes, and `nil` means no backend.
    thread_state.publish();

    let handle = Arc::new(Wlr { connection, seat, handles });
    std::thread::spawn(move || {
        while event_queue.blocking_dispatch(&mut thread_state).is_ok() && thread_state.listening {}
        debug!("zwlr_foreign_toplevel_manager_v1 dispatch thread exiting");
        thread_state.retire();
    });
    Some(handle)
}

fn with_handle(handle: &Handle, id: &str, action: &str, f: impl FnOnce(&ZwlrForeignToplevelHandleV1)) {
    let Some(toplevel) = handle.handles.lock().expect("wlr handles mutex poisoned").get(id).cloned() else {
        debug!("{action}({id:?}) has no live zwlr_foreign_toplevel_handle_v1; ignored");
        return;
    };
    f(&toplevel);
    if let Err(err) = handle.connection.flush() {
        error!("failed to flush {action}({id:?}): {err}");
    }
}

pub fn activate(handle: &Handle, id: &str) {
    with_handle(handle, id, "focus", |toplevel| toplevel.activate(&handle.seat));
}

pub fn close(handle: &Handle, id: &str) {
    with_handle(handle, id, "close", ZwlrForeignToplevelHandleV1::close);
}

pub fn set_fullscreen(handle: &Handle, id: &str, fullscreen: bool) {
    with_handle(handle, id, "set_fullscreen", |toplevel| {
        if fullscreen { toplevel.set_fullscreen(None) } else { toplevel.unset_fullscreen() }
    });
}

pub fn set_minimized(handle: &Handle, id: &str, minimized: bool) {
    with_handle(handle, id, "set_minimized", |toplevel| {
        if minimized { toplevel.set_minimized() } else { toplevel.unset_minimized() }
    });
}

pub fn set_maximized(handle: &Handle, id: &str, maximized: bool) {
    with_handle(handle, id, "set_maximized", |toplevel| {
        if maximized { toplevel.set_maximized() } else { toplevel.unset_maximized() }
    });
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    struct Wire;
    wayland_client::delegate_noop!(Wire: ignore wl_registry::WlRegistry);
    wayland_client::delegate_noop!(Wire: ignore WlSeat);
    wayland_client::delegate_noop!(Wire: ignore ZwlrForeignToplevelHandleV1);

    /// A `Wlr` whose toplevels "5" and "6" are live proxies, and a reader returning each request
    /// they have sent since the last read as "<request> <id>". Nothing serves the socket, so
    /// `wl_registry.bind` mints the proxies client-side with no global behind them: a protocol
    /// error a real compositor would answer, and a `wayland-client` that checked binds would fail
    /// this fixture loudly.
    pub(in super::super) fn wired() -> (Handle, impl FnMut() -> Vec<String>) {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let queue = connection.new_event_queue::<Wire>();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let seat: WlSeat = registry.bind(0, 1, &qh, ());
        let seat_id = seat.id().protocol_id();
        let toplevels = ["5", "6"].map(|id| (id, registry.bind::<ZwlrForeignToplevelHandleV1, _, _>(0, 3, &qh, ())));
        let ids: HashMap<u32, &str> = toplevels.iter().map(|(id, proxy)| (proxy.id().protocol_id(), *id)).collect();
        let handles = toplevels.into_iter().map(|(id, proxy)| (id.to_string(), proxy)).collect();
        let handle = Arc::new(Wlr { connection, seat, handles: Arc::new(Mutex::new(handles)) });
        let read = move || {
            use zwlr_foreign_toplevel_handle_v1 as request;
            let _keep_alive = &queue;
            let mut bytes = Vec::new();
            let _ = peer.read_to_end(&mut bytes);
            let words: Vec<u32> = bytes.as_chunks::<4>().0.iter().copied().map(u32::from_ne_bytes).collect();
            let mut requests = Vec::new();
            let mut at = 0;
            while at < words.len() {
                let (object, size, opcode) = (words[at], words[at + 1] >> 16, (words[at + 1] & 0xffff) as u16);
                assert!(size >= 8, "a wire message is at least its 8-byte header");
                if let Some(id) = ids.get(&object) {
                    let name = match opcode {
                        request::REQ_ACTIVATE_OPCODE if words[at + 2] == seat_id => "activate",
                        request::REQ_CLOSE_OPCODE => "close",
                        request::REQ_SET_FULLSCREEN_OPCODE if words[at + 2] == 0 => "set_fullscreen",
                        request::REQ_UNSET_FULLSCREEN_OPCODE => "unset_fullscreen",
                        request::REQ_SET_MINIMIZED_OPCODE => "set_minimized",
                        request::REQ_UNSET_MINIMIZED_OPCODE => "unset_minimized",
                        request::REQ_SET_MAXIMIZED_OPCODE => "set_maximized",
                        request::REQ_UNSET_MAXIMIZED_OPCODE => "unset_maximized",
                        _ => "unexpected",
                    };
                    requests.push(format!("{name} {id}"));
                }
                at += size as usize / 4;
            }
            requests
        };
        (handle, read)
    }

    /// Answers `peer` as a compositor with a seat, the toplevel manager and no window, until it hangs up.
    fn serve_no_windows(mut peer: UnixStream) {
        let event = |object: u32, opcode: u32, arguments: &[u32]| -> Vec<u8> {
            let size = 8 + 4 * arguments.len() as u32;
            [&[object, size << 16 | opcode], arguments].concat().into_iter().flat_map(u32::to_ne_bytes).collect()
        };
        let mut header = [0; 8];
        while peer.read_exact(&mut header).is_ok() {
            let [object, word] = [0, 4].map(|at| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap()));
            let mut arguments = vec![0; (word >> 16) as usize - 8];
            peer.read_exact(&mut arguments).unwrap();
            let new_id = || u32::from_ne_bytes(arguments[..4].try_into().unwrap());
            let reply = match (object, word & 0xffff) {
                // `wl_display.sync`: the callback's `done`.
                (1, 0) => event(new_id(), 0, &[0]),
                // `wl_display.get_registry`: one `global` each.
                (1, 1) => [(1, "wl_seat"), (2, "zwlr_foreign_toplevel_manager_v1")]
                    .into_iter()
                    .flat_map(|(name, interface)| {
                        let mut text = interface.as_bytes().to_vec();
                        text.resize((interface.len() / 4 + 1) * 4, 0);
                        let text = text.as_chunks::<4>().0.iter().copied().map(u32::from_ne_bytes);
                        let arguments: Vec<_> =
                            [name, interface.len() as u32 + 1].into_iter().chain(text).chain([1]).collect();
                        event(new_id(), 0, &arguments)
                    })
                    .collect(),
                _ => continue,
            };
            std::io::Write::write_all(&mut peer, &reply).unwrap();
        }
    }

    #[test]
    fn a_session_with_no_window_open_lists_none_rather_than_nothing() {
        let (socket, peer) = UnixStream::pair().unwrap();
        std::thread::spawn(move || serve_no_windows(peer));
        let state = Arc::new(Mutex::new(WindowsState::default()));
        let (events, _pushed) = tokio::sync::mpsc::unbounded_channel();
        let publisher = StatePublisher::new(Arc::clone(&state), events, "wlr_foreign_toplevel");
        let connection = Connection::from_socket(socket).unwrap();
        let handle = connect_on(connection, Arc::new(Mutex::new(Some(publisher))));
        assert!(handle.is_some());
        let state = state.lock().unwrap();
        assert_eq!((state.source.as_str(), state.windows.len()), ("wlr_foreign_toplevel", 0));
    }

    #[test]
    fn a_window_id_names_no_capture() {
        assert_eq!(window_id(8), "wlr8:");
    }
}
