//! niri, reached over `$NIRI_SOCKET`.
//!
//! The only file naming `niri_ipc`. `workspaces/controller.rs` owns payload, reduction, and publish
//! in terms of `WorkspaceRow`/`ActiveClient`; this maps niri types and drives the loop.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use shared::{debug, warn};

use super::{
    Compositor, End, OutputsDone, Sinks, client_pid, connect, focused_window, keep_following, lost, run_in_order,
    socket_var,
};
use crate::capabilities::RETRY_FIRST;
use crate::capabilities::keyboard::controller::LayoutSink;
use crate::capabilities::outputs::{Change, Head, Outcome};
use crate::capabilities::privacy::DirectCapture;
use crate::capabilities::windows::controller::WindowEntry;
use crate::capabilities::workspaces::controller::WorkspaceRow;

/// niri workspaces reduced to the common input. Clone `name` and `output` per event; a session has
/// only a handful of workspaces.
///
/// `populated`/`app_id` (ADR-0117) use `Window.workspace_id`: focused window id when focused
/// there, otherwise the lowest id because the map has no order and the compositor's first tile is
/// not on the wire. Empty `app_id` is `None`.
fn workspace_rows(
    workspaces: &HashMap<u64, niri_ipc::Workspace>,
    windows: &HashMap<u64, niri_ipc::Window>,
) -> Vec<WorkspaceRow> {
    workspaces
        .values()
        .map(|workspace| {
            let standing = windows
                .values()
                .filter(|window| window.workspace_id == Some(workspace.id))
                .min_by_key(|window| (!window.is_focused, window.id));
            WorkspaceRow {
                id: workspace.id.to_string(),
                number: Some(u32::from(workspace.idx)),
                name: workspace.name.clone(),
                output: workspace.output.clone(),
                is_active: workspace.is_active,
                is_focused: workspace.is_focused,
                populated: standing.is_some(),
                app_id: standing.and_then(|window| window.app_id.clone()).filter(|id| !id.is_empty()),
                window_id: standing.map(|w| w.id.to_string()),
                urgent: workspace.is_urgent,
            }
        })
        .collect()
}

fn focused_at(window: &niri_ipc::Window) -> Option<(u64, u32)> {
    window.focus_timestamp.map(|at| (at.secs, at.nanos))
}

/// Every niri window, for `windows`. `output` joins through `workspace_id`: niri's `Window` has no
/// output field of its own. Sorted by ascending window id, since niri's ids climb monotonically
/// and the source map has no order.
fn window_rows(
    windows: &HashMap<u64, niri_ipc::Window>,
    workspaces: &HashMap<u64, niri_ipc::Workspace>,
) -> Vec<WindowEntry> {
    let mut ordered: Vec<&niri_ipc::Window> = windows.values().collect();
    ordered.sort_by_key(|window| window.id);
    let mut stamps: Vec<_> = ordered.iter().filter_map(|window| focused_at(window)).collect();
    stamps.sort_by(|a, b| b.cmp(a));
    ordered
        .into_iter()
        .map(|window| WindowEntry {
            id: window.id.to_string(),
            title: window.title.clone().unwrap_or_default(),
            app_id: window.app_id.clone().unwrap_or_default(),
            workspace_id: window.workspace_id.map(|id| id.to_string()),
            output: window.workspace_id.and_then(|id| workspaces.get(&id)).and_then(|ws| ws.output.clone()),
            focused: window.is_focused,
            focus_order: focused_at(window).and_then(|at| stamps.iter().position(|s| *s == at)).map_or(0, |at| at + 1),
            floating: Some(window.is_floating),
            fullscreen: None,
            minimized: None,
            maximized: None,
            column: window.layout.pos_in_scrolling_layout.map(|(column, _)| column),
            tile: window.layout.pos_in_scrolling_layout.map(|(_, tile)| tile),
            pid: window.pid.and_then(|pid| client_pid(pid.into())),
            urgent: window.is_urgent,
        })
        .collect()
}

/// niri's three state parts, reset together.
#[derive(Default)]
struct Parts {
    workspaces: niri_ipc::state::WorkspacesState,
    windows: niri_ipc::state::WindowsState,
    overview: niri_ipc::state::OverviewState,
}

impl Parts {
    /// Whether `niri_ipc::state` would `.expect`-panic on `event`: it names a workspace or window
    /// these parts never saw. Release builds abort on panic, so this is checked, not caught.
    ///
    /// ponytail: matches the `.expect` sites of niri_ipc 26.12.0; re-audit `niri_ipc::state` on upgrade.
    fn desynced(&self, event: &niri_ipc::Event) -> bool {
        use niri_ipc::Event::*;
        match event {
            WorkspaceActivated { id, .. } => !self.workspaces.workspaces.contains_key(id),
            WorkspaceActiveWindowChanged { workspace_id, .. } => !self.workspaces.workspaces.contains_key(workspace_id),
            WindowClosed { id } => !self.windows.windows.contains_key(id),
            WindowLayoutsChanged { changes } => changes.iter().any(|(id, _)| !self.windows.windows.contains_key(id)),
            _ => false,
        }
    }

    /// Whether a published row reads what `event`, not yet applied, changes. A resize sends a layout
    /// change per frame, of which rows read only the column and tile.
    fn moves_rows(&self, event: &niri_ipc::Event) -> bool {
        match event {
            // Follows a `WindowFocusChanged` by up to 750 ms, which `windows` has already ordered by.
            niri_ipc::Event::WindowFocusTimestampChanged { .. }
            | niri_ipc::Event::WorkspaceActiveWindowChanged { .. } => false,
            niri_ipc::Event::WindowLayoutsChanged { changes } => changes.iter().any(|(id, layout)| {
                self.windows.windows.get(id).map(|window| window.layout.pos_in_scrolling_layout)
                    != Some(layout.pos_in_scrolling_layout)
            }),
            _ => true,
        }
    }

    /// `EventStreamStatePart::apply` returns ignored events, so one `let` chain passes each event
    /// down the parts that did not want it. `false` leaves the parts untouched when
    /// [`Self::desynced`]; the caller starts over on a fresh stream.
    fn apply(&mut self, event: niri_ipc::Event) -> bool {
        use niri_ipc::state::EventStreamStatePart;
        if self.desynced(&event) {
            return false;
        }
        if let Some(event) = self.workspaces.apply(event)
            && let Some(event) = self.windows.apply(event)
        {
            self.overview.apply(event);
        }
        true
    }
}

/// Applies a niri cast event to the captures that skip PipeWire, by stream; `false` for any other event.
/// Not `niri_ipc::state::CastsState`, which panics on the end of a cast it never saw.
fn apply_cast(captures: &mut BTreeMap<u64, DirectCapture>, event: &niri_ipc::Event) -> bool {
    if matches!(event, niri_ipc::Event::CastsChanged { .. }) {
        captures.clear();
    }
    let mut set = |cast: &niri_ipc::Cast| {
        if cast.is_active && cast.kind != niri_ipc::CastKind::PipeWire {
            let pid = cast.pid.and_then(|pid| client_pid(pid.into()));
            captures.insert(cast.stream_id, DirectCapture { id: cast.stream_id, pid });
        } else {
            captures.remove(&cast.stream_id);
        }
    };
    match event {
        niri_ipc::Event::CastsChanged { casts } => casts.iter().for_each(set),
        niri_ipc::Event::CastStartedOrChanged { cast } => set(cast),
        niri_ipc::Event::CastStopped { stream_id } => drop(captures.remove(stream_id)),
        _ => return false,
    }
    true
}

/// Folds one event stream into the published state.
fn follow(mut stream: impl BufRead, sinks: &mut Sinks) -> End {
    let mut line = String::new();
    let mut parts = Parts::default();
    let mut layout_names = Vec::new();
    let mut captures = BTreeMap::new();
    loop {
        line.clear();
        let event = match stream.read_line(&mut line).and_then(|_| Ok(serde_json::from_str(&line)?)) {
            Ok(event) => event,
            Err(err) if undecodable(&err) => {
                warn!("skipped a niri event this niri-ipc cannot decode: {err}");
                continue;
            }
            Err(err) => {
                warn!("niri event stream ended: {err}");
                return lost(sinks, Some(false));
            }
        };
        if sinks.keyboard.apply_niri(&mut layout_names, &event) {
            continue;
        }
        if apply_cast(&mut captures, &event) {
            sinks.captures.send_replace(captures.values().cloned().collect());
            continue;
        }
        if let niri_ipc::Event::ConfigLoaded { failed: false } = event {
            sinks.reloads.ring();
        }
        let moves_rows = parts.moves_rows(&event);
        if !parts.apply(event) {
            warn!("niri event state went out of sync; restarting the event stream");
            return lost(sinks, Some(false));
        }
        if !moves_rows {
            continue;
        }

        let rows = workspace_rows(&parts.workspaces.workspaces, &parts.windows.windows);
        let windows = window_rows(&parts.windows.windows, &parts.workspaces.workspaces);
        let workspaces_alive =
            sinks.workspaces.publish(&rows, focused_window(&windows).as_ref(), None, Some(parts.overview.is_open));
        let windows_alive = sinks.windows.publish(windows);
        if !workspaces_alive && !windows_alive {
            return End::Unwanted;
        }
    }
}

/// A line niri sent but niri-ipc can't decode (a newer niri's event kind or shape), already
/// consumed from the stream; socket end reads as `UnexpectedEof`, so it stays fatal.
fn undecodable(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::InvalidData
}

fn workspace_reference(id: &str) -> Option<niri_ipc::WorkspaceReferenceArg> {
    let parsed = id.parse::<u64>().ok().map(niri_ipc::WorkspaceReferenceArg::Id);
    if parsed.is_none() {
        warn!("{id:?} is not a niri workspace id; ignored");
    }
    parsed
}

/// Turning a screen on comes last, so it starts with its new mode.
fn output_requests(head: &Head, change: Change) -> Vec<niri_ipc::Request> {
    use niri_ipc::{ConfiguredMode, ModeToSet, OutputAction, ScaleToSet};
    let mode = change.mode.map(|mode| {
        let size = |pixels| u16::try_from(pixels).unwrap_or(u16::MAX);
        let refresh = (mode.refresh > 0).then_some(f64::from(mode.refresh) / 1000.0);
        let asked = ConfiguredMode { width: size(mode.width), height: size(mode.height), refresh };
        // An unlisted `Mode` falls back to the preferred one.
        if head.modes.contains(&mode) {
            OutputAction::Mode { mode: ModeToSet::Specific(asked) }
        } else {
            OutputAction::CustomMode { mode: asked }
        }
    });
    let scale = change.scale.map(|scale| OutputAction::Scale { scale: ScaleToSet::Specific(scale) });
    let power = change.enabled.map(|on| if on { OutputAction::On } else { OutputAction::Off });
    let actions = mode.into_iter().chain(scale).chain(power);
    actions.map(|action| niri_ipc::Request::Output { output: head.name.clone(), action }).collect()
}

fn window_id(id: &str) -> Option<u64> {
    let parsed = id.parse().ok();
    if parsed.is_none() {
        debug!("{id:?} is not a niri window id; ignored");
    }
    parsed
}

/// `$NIRI_SOCKET` with its event stream requested, ready for [`follow`]. Blocks on niri's reply, so
/// callers run it off the main task. No timeout: events come whenever they do.
fn niri_event_stream() -> std::io::Result<BufReader<UnixStream>> {
    let path = socket_var(niri_ipc::socket::SOCKET_PATH_ENV).ok_or(std::io::ErrorKind::NotFound)?;
    let mut stream = BufReader::new(UnixStream::connect(path)?);
    let reply = ask(&mut stream, &niri_ipc::Request::EventStream)?;
    accepted(&reply, "the EventStream request")?;
    let _ = stream.get_ref().shutdown(std::net::Shutdown::Write);
    Ok(stream)
}

fn ask(stream: &mut BufReader<UnixStream>, request: &niri_ipc::Request) -> std::io::Result<String> {
    let line = serde_json::to_string(request).map_err(std::io::Error::other)? + "\n";
    stream.get_mut().write_all(line.as_bytes())?;
    let mut reply = String::new();
    stream.read_line(&mut reply)?;
    Ok(reply)
}

/// Niri's refusal as an error. Not `niri_ipc::Reply`: decoding every kind of answer is 100 KB of code.
fn accepted(reply: &str, asked: &str) -> std::io::Result<()> {
    serde_json::from_str::<Result<serde::de::IgnoredAny, String>>(reply)?
        .map(drop)
        .map_err(|refusal| std::io::Error::other(format!("niri refused {asked}: {refusal}")))
}

/// One niri request on a fresh connection (the event stream's write half is shut down), through
/// [`connect`]'s timeouts. The connect itself cannot stall on a unix socket short of a full backlog.
pub(super) fn niri_request(path: &Path, request: &niri_ipc::Request) -> std::io::Result<String> {
    ask(&mut BufReader::new(connect(path)?), request)
}

/// Whether `id` sits in a column: `false` for a floating or unknown window.
fn in_a_column(path: &Path, id: u64) -> std::io::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Reply {
        #[serde(rename = "Windows")]
        windows: Vec<niri_ipc::Window>,
    }
    let reply = niri_request(path, &niri_ipc::Request::Windows)?;
    let Reply { windows } = serde_json::from_str::<Result<_, String>>(&reply)?.map_err(std::io::Error::other)?;
    Ok(windows.iter().any(|window| window.id == id && window.layout.pos_in_scrolling_layout.is_some()))
}

/// One action, blocking; niri's refusal is an error.
fn niri_act(path: &Path, action: niri_ipc::Action) -> std::io::Result<()> {
    let label = format!("{action:?}");
    accepted(&niri_request(path, &niri_ipc::Request::Action(action))?, &label)
}

/// One niri action, fire-and-forget.
fn niri_action(action: niri_ipc::Action, capability: &'static str) {
    niri_job(format!("{action:?}"), capability, move |path| niri_act(path, action));
}

/// `job` on `$NIRI_SOCKET` through [`run_in_order`].
fn niri_job(label: String, capability: &'static str, job: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static) {
    run_in_order(move || {
        let Some(path) = socket_var(niri_ipc::socket::SOCKET_PATH_ENV) else {
            return debug!("{capability}: {} is unset; {label} ignored", niri_ipc::socket::SOCKET_PATH_ENV);
        };
        if let Err(err) = job(&path) {
            debug!("{capability}: {label} failed: {err}");
        }
    });
}

impl LayoutSink {
    /// Applies a niri layout event; `false` for any other. `names` carries the list between a
    /// `KeyboardLayoutsChanged` and the `KeyboardLayoutSwitched` events after it.
    fn apply_niri(&self, names: &mut Vec<String>, event: &niri_ipc::Event) -> bool {
        let idx = match event {
            niri_ipc::Event::KeyboardLayoutsChanged { keyboard_layouts } => {
                names.clone_from(&keyboard_layouts.names);
                keyboard_layouts.current_idx
            }
            niri_ipc::Event::KeyboardLayoutSwitched { idx } => *idx,
            _ => return false,
        };
        let active = names.get(usize::from(idx)).map_or("", String::as_str);
        self.write_named(active, u32::from(idx), Some(names));
        true
    }
}

/// niri over `$NIRI_SOCKET`.
pub struct Niri;

impl Compositor for Niri {
    fn spawn_reader(&self, mut sinks: Sinks) {
        std::thread::spawn(move || {
            keep_following("niri", RETRY_FIRST, niri_event_stream, |stream| follow(stream, &mut sinks));
        });
    }

    fn announces_reload(&self) -> bool {
        true
    }

    fn power_outputs(&self, on: bool) -> bool {
        let action = if on { niri_ipc::Action::PowerOnMonitors {} } else { niri_ipc::Action::PowerOffMonitors {} };
        niri_action(action, "outputs");
        true
    }

    /// Over wlr-output-management niri replaces its whole list of `output` blocks with the heads named,
    /// losing the user's for a monitor that is unplugged, and stores a panel the closed lid put out as
    /// turned off. Its IPC edits one block.
    fn apply_outputs(&self, heads: &[Head], changes: &[(String, Change)], done: OutputsDone) -> bool {
        let known = |name: &String| heads.iter().find(|head| head.name == *name);
        let requests = changes.iter().filter_map(|(name, change)| Some(output_requests(known(name)?, *change)));
        let requests: Vec<_> = requests.flatten().collect();
        run_in_order(move || {
            let Some(path) = socket_var(niri_ipc::socket::SOCKET_PATH_ENV) else { return done(Outcome::Refused) };
            let sent =
                requests.iter().try_for_each(|request| accepted(&niri_request(&path, request)?, "an output change"));
            // niri answers `Applied` before it applies. This one it answers from the same queue, after them.
            let sent = sent.and_then(|()| niri_request(&path, &niri_ipc::Request::FocusedOutput));
            done(match sent {
                Ok(_) => Outcome::Handled,
                Err(err) => {
                    debug!("outputs: niri did not take a change: {err}");
                    Outcome::Refused
                }
            });
        });
        true
    }

    /// `workspaces:focus(id)`. `WorkspaceReferenceArg::Id`, not `Index`: `number` shifts on reorder and
    /// could focus the wrong workspace.
    fn focus_workspace(&self, id: &str) {
        let Some(reference) = workspace_reference(id) else { return };
        niri_action(niri_ipc::Action::FocusWorkspace { reference, skip_animation: false }, "workspaces");
    }

    fn focus_window(&self, id: &str) {
        let Some(id) = window_id(id) else { return };
        niri_action(niri_ipc::Action::FocusWindow { id }, "windows");
    }

    fn close_window(&self, id: &str) {
        let Some(id) = window_id(id) else { return };
        niri_action(niri_ipc::Action::CloseWindow { id: Some(id) }, "windows");
    }

    /// niri before 26.12 refuses this one and `set_maximized`. Its toggles are no stand-in: it never
    /// reports the state, so a toggle could undo the request.
    fn set_fullscreen(&self, id: &str, fullscreen: bool) {
        let Some(id) = window_id(id) else { return };
        let action = if fullscreen {
            niri_ipc::Action::SetWindowFullscreen { id: Some(id) }
        } else {
            niri_ipc::Action::UnsetWindowFullscreen { id: Some(id) }
        };
        niri_action(action, "windows");
    }

    fn set_maximized(&self, id: &str, maximized: bool) {
        let Some(id) = window_id(id) else { return };
        let action = if maximized {
            niri_ipc::Action::SetWindowMaximizedToEdges { id: Some(id) }
        } else {
            niri_ipc::Action::UnsetWindowMaximizedToEdges { id: Some(id) }
        };
        niri_action(action, "windows");
    }

    fn move_window(&self, id: &str, workspace_id: &str) {
        let Some(reference) = workspace_reference(workspace_id) else { return };
        let Some(id) = window_id(id) else { return };
        niri_action(
            niri_ipc::Action::MoveWindowToWorkspace { window_id: Some(id), reference, focus: false },
            "windows",
        );
    }

    /// niri moves only the focused column, so this focuses the window first and leaves it focused:
    /// niri has no batch request and redraws between two, so restoring focus would show both
    /// switches and could undo one the user made meanwhile. An unknown or floating window is checked
    /// for first, since the focus would fail and the move would take the user's own column.
    /// ponytail: if the window closes or floats after that check, or focus changes before the move,
    /// the column focused by then moves instead; fix it when niri takes a window id here.
    fn move_window_to_index(&self, id: &str, index: usize) {
        let Some(id) = window_id(id) else { return };
        niri_job(format!("move of window {id} to column {index}"), "windows", move |path| {
            if !in_a_column(path, id)? {
                debug!("window {id} is in no column; move to column {index} ignored");
                return Ok(());
            }
            niri_act(path, niri_ipc::Action::FocusWindow { id })?;
            niri_act(path, niri_ipc::Action::MoveColumnToIndex { index, focus: true })
        });
    }

    fn set_floating(&self, id: &str, floating: bool) {
        let Some(id) = window_id(id) else { return };
        let action = if floating {
            niri_ipc::Action::MoveWindowToFloating { id: Some(id) }
        } else {
            niri_ipc::Action::MoveWindowToTiling { id: Some(id) }
        };
        niri_action(action, "windows");
    }

    /// niri before 26.12 refuses it.
    fn redraw_all(&self) {
        niri_action(niri_ipc::Action::ForceSendFrameCallbacks {}, "appearance");
    }

    /// niri clamps `index`, reads `0` as `1` and ignores an unknown id.
    fn move_workspace_to_index(&self, id: &str, index: usize) {
        let Some(reference) = workspace_reference(id) else { return };
        niri_action(niri_ipc::Action::MoveWorkspaceToIndex { index, reference: Some(reference) }, "workspaces");
    }

    fn set_overview(&self, open: bool) {
        let action = if open { niri_ipc::Action::OpenOverview {} } else { niri_ipc::Action::CloseOverview {} };
        niri_action(action, "workspaces");
    }

    fn switch_layout(&self, index: usize) {
        // A command supplies an unbounded u64, while niri's wire protocol takes u8. Reject overflow
        // instead of truncating 256 to 0.
        let Ok(index) = u8::try_from(index) else {
            debug!("switch_layout index {index} is out of range for niri (must fit in a u8); ignored");
            return;
        };
        let layout = niri_ipc::LayoutSwitchTarget::Index(index);
        niri_action(niri_ipc::Action::SwitchLayout { layout }, "keyboard");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::keyboard::xkb::tests::{FIXTURE, layout};
    use crate::compositor::CompositorKind;
    use crate::compositor::test_support::sinks;

    /// Fixtures deserialize niri wire JSON, copied from live `niri msg -j workspaces`/`-j windows`
    /// rather than struct literals. A renamed field breaks them; the wire contract is the niri
    /// upgrade boundary, so tests stay with the adaptor.
    fn workspace(id: u64, idx: u8, output: &str, is_active: bool, is_focused: bool) -> niri_ipc::Workspace {
        serde_json::from_value(serde_json::json!({
            "id": id, "idx": idx, "name": null, "output": output,
            "is_urgent": false, "is_active": is_active, "is_focused": is_focused, "active_window_id": null
        }))
        .unwrap()
    }

    fn window(id: u64, title: &str, app_id: &str, is_focused: bool, is_floating: bool) -> niri_ipc::Window {
        serde_json::from_value(serde_json::json!({
            "id": id, "title": title, "app_id": app_id, "pid": 1481, "workspace_id": 5,
            "is_focused": is_focused, "is_floating": is_floating, "is_urgent": false,
            "layout": {
                "pos_in_scrolling_layout": [3, 1], "tile_size": [1920.0, 1200.0], "window_size": [1920, 1200],
                "tile_pos_in_workspace_view": null, "window_offset_in_tile": [0.0, 0.0]
            },
            "focus_timestamp": null
        }))
        .unwrap()
    }

    fn map<T>(items: Vec<(u64, T)>) -> HashMap<u64, T> {
        items.into_iter().collect()
    }

    #[test]
    fn workspace_rows_carry_every_field_the_reduction_reads() {
        let rows = workspace_rows(
            &map(vec![(5, workspace(5, 2, "eDP-1", true, true))]),
            &map(vec![(2, window(2, "src/main.rs - Neovim", "kitty", true, true))]),
        );

        assert_eq!(
            rows,
            vec![WorkspaceRow {
                id: "5".to_string(),
                number: Some(2),
                name: None,
                output: Some("eDP-1".to_string()),
                is_active: true,
                is_focused: true,
                populated: true,
                app_id: Some("kitty".to_string()),
                window_id: Some("2".to_string()),
                urgent: false,
            }]
        );
    }

    #[test]
    fn workspace_rows_stand_a_workspace_in_by_its_focused_window_else_its_lowest_id() {
        let workspaces =
            map(vec![(5, workspace(5, 1, "eDP-1", true, true)), (6, workspace(6, 2, "eDP-1", false, false))]);
        let mut elsewhere = window(30, "Sign in | Slack", "slack", false, false);
        elsewhere.workspace_id = Some(6);
        let windows = map(vec![
            (14, window(14, "Inbox", "thunderbird", false, false)),
            (2, window(2, "src/main.rs - Neovim", "kitty", true, true)),
            (30, elsewhere),
        ]);

        let rows = workspace_rows(&workspaces, &windows);
        let app_of = |id: u64| rows.iter().find(|row| row.id == id.to_string()).unwrap().app_id.clone();
        let window_of = |id: u64| rows.iter().find(|row| row.id == id.to_string()).unwrap().window_id.clone();

        assert_eq!(app_of(5).as_deref(), Some("kitty"), "focus wins over a lower id");
        assert_eq!(window_of(5).as_deref(), Some("2"));
        assert_eq!(app_of(6).as_deref(), Some("slack"));
        assert_eq!(window_of(6).as_deref(), Some("30"));

        let mut unfocused = windows.clone();
        unfocused.get_mut(&2).unwrap().is_focused = false;
        let rows = workspace_rows(&workspaces, &unfocused);
        assert_eq!(rows.iter().find(|row| row.id == "5").unwrap().app_id.as_deref(), Some("kitty"), "lowest id");
        assert_eq!(rows.iter().find(|row| row.id == "5").unwrap().window_id.as_deref(), Some("2"));
    }

    #[test]
    fn window_rows_carries_every_window_ordered_by_id_and_joins_output_through_workspace() {
        let workspaces = map(vec![(5, workspace(5, 1, "eDP-1", true, true))]);
        let windows = map(vec![
            (14, window(14, "Sign in | Slack", "slack", false, false)),
            (2, window(2, "src/main.rs - Neovim", "kitty", true, true)),
        ]);

        let rows = window_rows(&windows, &workspaces);

        assert_eq!(rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["2", "14"], "ascending window id");
        let kitty = &rows[0];
        assert_eq!(kitty.title, "src/main.rs - Neovim");
        assert_eq!(kitty.app_id, "kitty");
        assert_eq!(kitty.workspace_id, Some("5".to_string()));
        assert_eq!(kitty.output.as_deref(), Some("eDP-1"));
        assert!(kitty.focused);
        assert_eq!(kitty.floating, Some(true));
        assert_eq!((kitty.fullscreen, kitty.minimized, kitty.maximized), (None, None, None));
        assert_eq!((kitty.column, kitty.tile, kitty.pid), (Some(3), Some(1), Some(1481)));

        let stamped = |id, secs| niri_ipc::Window {
            focus_timestamp: Some(niri_ipc::Timestamp { secs, nanos: 0 }),
            ..window(id, "", "", false, false)
        };
        let windows = map(vec![(1, stamped(1, 10)), (2, stamped(2, 30)), (3, window(3, "", "", false, false))]);
        let order: Vec<_> = window_rows(&windows, &workspaces).iter().map(|row| row.focus_order).collect();
        assert_eq!(order, [2, 1, 0], "the latest first, 0 for a window niri never saw focused");

        let mut portal = window(2, "Open File", "", false, true);
        (portal.pid, portal.layout.pos_in_scrolling_layout) = (None, None);
        let rows = window_rows(&map(vec![(2, portal)]), &workspaces);
        assert_eq!((rows[0].column, rows[0].tile, rows[0].pid), (None, None, None));
    }

    /// A window id, its column and tile, and its width.
    type LayoutChange = (u64, Option<(usize, usize)>, f64);

    fn layouts_changed(changes: &[LayoutChange]) -> niri_ipc::Event {
        let changes = changes.iter().map(|&(id, pos, width)| {
            let mut layout = window(id, "", "", false, false).layout;
            (layout.pos_in_scrolling_layout, layout.tile_size.0) = (pos, width);
            (id, layout)
        });
        niri_ipc::Event::WindowLayoutsChanged { changes: changes.collect() }
    }

    #[test]
    fn follow_publishes_a_moved_column_and_stays_quiet_through_a_resize() {
        let lines = |changes: &[&[LayoutChange]]| {
            let opened = niri_ipc::Event::WindowsChanged { windows: vec![window(2, "", "", true, false)] };
            std::iter::once(event_line(&opened))
                .chain(changes.iter().map(|c| event_line(&layouts_changed(c))))
                .collect()
        };
        let signals = |lines| {
            let mut windows = run_follow(lines).win_rx;
            std::iter::from_fn(|| windows.try_recv().ok()).count()
        };

        // The window opening and the closing stream signal once each.
        assert_eq!(signals(lines(&[&[(2, Some((3, 1)), 900.0)], &[(2, Some((3, 1)), 901.0)]])), 2);
        assert_eq!(signals(lines(&[&[(2, Some((3, 1)), 900.0)], &[(2, Some((1, 1)), 900.0)]])), 3);
        assert_eq!(signals(lines(&[&[(2, Some((3, 2)), 900.0)], &[(2, None, 900.0)]])), 4, "tile, then no column");
    }

    #[test]
    fn parts_apply_guards_every_unseen_id_and_accepts_seen_ones() {
        let layout = window(2, "", "", false, false).layout;
        let mut parts = Parts::default();
        for unseen in [
            niri_ipc::Event::WorkspaceActivated { id: 5, focused: true },
            niri_ipc::Event::WorkspaceActiveWindowChanged { workspace_id: 5, active_window_id: Some(2) },
            niri_ipc::Event::WindowClosed { id: 2 },
            niri_ipc::Event::WindowLayoutsChanged { changes: vec![(2, layout.clone())] },
        ] {
            assert!(!parts.apply(unseen), "niri-ipc would panic on an unseen id");
        }

        assert!(
            parts.apply(niri_ipc::Event::WorkspacesChanged { workspaces: vec![workspace(5, 1, "eDP-1", true, true)] })
        );
        assert!(parts.apply(niri_ipc::Event::WindowsChanged {
            windows: vec![window(2, "term", "kitty", true, false), window(3, "docs", "firefox", false, false)],
        }));

        assert!(
            !parts.apply(niri_ipc::Event::WindowLayoutsChanged {
                changes: vec![(2, layout.clone()), (99, layout.clone())],
            })
        );
        for seen in [
            niri_ipc::Event::WorkspaceActivated { id: 5, focused: false },
            niri_ipc::Event::WorkspaceActiveWindowChanged { workspace_id: 5, active_window_id: Some(2) },
            niri_ipc::Event::WindowLayoutsChanged { changes: vec![(2, layout)] },
            niri_ipc::Event::WindowClosed { id: 2 },
        ] {
            assert!(parts.apply(seen));
        }
        assert!(!parts.apply(niri_ipc::Event::WindowClosed { id: 2 }), "window 2 is gone after closing");
    }

    struct FollowRun {
        end: End,
        ws_state: std::sync::Arc<std::sync::Mutex<shared::state::workspaces::WorkspacesState>>,
        win_state: std::sync::Arc<std::sync::Mutex<shared::state::windows::WindowsState>>,
        keyboard: LayoutSink,
        reloads: usize,
        ws_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
        win_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    }

    /// Drives `follow` over `lines` to the end of input, on a bounded thread so a broken EOF guard
    /// fails fast.
    fn run_follow(lines: Vec<String>) -> FollowRun {
        let (mut sinks, (ws_state, win_state), (ws_rx, win_rx)) = sinks(CompositorKind::Niri, FIXTURE);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let keyboard = sinks.keyboard.clone();
        let reloads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rung = reloads.clone();
        sinks.reloads.answer(move || {
            rung.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        std::thread::spawn(move || {
            let stream = std::io::Cursor::new(lines.join("\n") + "\n");
            let _ = done_tx.send(follow(stream, &mut sinks));
        });
        let end = done_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("follow did not finish in time");
        let reloads = reloads.load(std::sync::atomic::Ordering::Relaxed);
        FollowRun { end, ws_state, win_state, keyboard, ws_rx, win_rx, reloads }
    }

    fn event_line(event: &niri_ipc::Event) -> String {
        serde_json::to_string(event).unwrap()
    }

    #[test]
    fn follow_skips_unknown_events_applies_later_events_and_clears_on_eof() {
        let layouts: niri_ipc::KeyboardLayouts =
            serde_json::from_value(serde_json::json!({ "names": ["English (US)", "Arabic"], "current_idx": 1 }))
                .unwrap();
        let lines = vec![
            event_line(&niri_ipc::Event::WorkspacesChanged { workspaces: vec![workspace(5, 1, "eDP-1", true, true)] }),
            r#"{"ScreencastStarted":{"id":1}}"#.to_string(),
            r#"{"CastsChanged":{"casts":[]}}"#.to_string(),
            event_line(&niri_ipc::Event::WindowsChanged { windows: vec![window(2, "term", "kitty", true, false)] }),
            event_line(&niri_ipc::Event::KeyboardLayoutsChanged { keyboard_layouts: layouts }),
            event_line(&niri_ipc::Event::WindowFocusTimestampChanged { id: 2, focus_timestamp: None }),
            event_line(&niri_ipc::Event::OverviewOpenedOrClosed { is_open: true }),
            event_line(&niri_ipc::Event::ConfigLoaded { failed: true }),
            event_line(&niri_ipc::Event::ConfigLoaded { failed: false }),
        ];

        // The rows are not published again for a cast.
        let mut ran = run_follow(lines);

        assert_eq!(ran.end, End::Lost);
        assert_eq!(ran.reloads, 1, "a config niri refused changed nothing");
        let ws = ran.ws_state.lock().unwrap();
        assert!(ws.outputs.is_empty() && ws.active_client.is_none() && ws.overview_open == Some(false));
        assert!(ran.win_state.lock().unwrap().windows.is_empty());
        assert_eq!(ran.keyboard.state.lock().unwrap().active_layout, "Arabic");
        assert_eq!(std::iter::from_fn(|| ran.ws_rx.try_recv().ok()).count(), 4);
        assert_eq!(std::iter::from_fn(|| ran.win_rx.try_recv().ok()).count(), 3);
    }

    /// Wire JSON as niri 26.12 writes it.
    #[test]
    fn casts_outside_pipewire_are_captures_until_they_stop() {
        let cast = |stream: u64, kind: &str, active: bool, pid: serde_json::Value| {
            serde_json::json!({ "stream_id": stream, "session_id": 1, "kind": kind, "target": { "Output": { "name": "DP-1" } },
                "is_dynamic_target": false, "is_active": active, "pid": pid, "pw_node_id": null })
        };
        let mut captures = BTreeMap::new();
        let mut after = |event: serde_json::Value| {
            assert!(apply_cast(&mut captures, &serde_json::from_value(event).unwrap()));
            captures.values().map(|capture| (capture.id, capture.pid)).collect::<Vec<_>>()
        };
        let started = |cast| serde_json::json!({ "CastStartedOrChanged": { "cast": cast } });
        let stopped = |stream: u64| serde_json::json!({ "CastStopped": { "stream_id": stream } });

        let casts = [cast(3, "WlrScreencopy", true, 30.into()), cast(4, "PipeWire", true, 40.into())];
        assert_eq!(after(serde_json::json!({ "CastsChanged": { "casts": casts } })), [(3, Some(30))]);
        assert_eq!(
            after(started(cast(5, "ExtImageCopyCapture", true, serde_json::Value::Null))),
            [(3, Some(30)), (5, None)]
        );
        assert_eq!(after(started(cast(3, "WlrScreencopy", false, 30.into()))), [(5, None)], "paused");
        assert_eq!(after(stopped(9)), [(5, None)], "one never seen");
        assert_eq!(after(stopped(5)), []);
        assert!(!apply_cast(&mut captures, &niri_ipc::Event::WindowClosed { id: 3 }));
    }

    #[test]
    fn a_niri_switch_names_its_layout_from_the_last_list_and_signals_once_keyboard_listens() {
        let sink = LayoutSink::new(Path::new(FIXTURE));
        let mut names = Vec::new();
        let layouts: niri_ipc::KeyboardLayouts = serde_json::from_value(
            serde_json::json!({ "names": ["English (US)", "Arabic", "Cherokee"], "current_idx": 0 }),
        )
        .unwrap();
        assert!(sink.apply_niri(&mut names, &niri_ipc::Event::KeyboardLayoutsChanged { keyboard_layouts: layouts }));

        let first = sink.state.lock().unwrap().clone();
        assert_eq!(
            (first.active_layout_code.as_deref(), first.active_layout_short.as_deref()),
            (Some("us"), Some("en"))
        );

        let (events, mut signals) = tokio::sync::mpsc::unbounded_channel();
        sink.events.set(events).unwrap();
        assert!(sink.apply_niri(&mut names, &niri_ipc::Event::KeyboardLayoutSwitched { idx: 1 }));
        assert!(!sink.apply_niri(&mut names, &niri_ipc::Event::OverviewOpenedOrClosed { is_open: true }));

        let guard = sink.state.lock().unwrap();
        assert_eq!((guard.active_layout.as_str(), guard.active_layout_index, guard.layout_count), ("Arabic", 1, 3));
        assert_eq!((guard.active_layout_code.as_deref(), guard.active_layout_short.as_deref()), (None, None));
        assert_eq!(
            guard.layouts.as_deref().unwrap(),
            [
                layout("English (US)", Some("us"), Some("en")),
                layout("Arabic", None, None),
                layout("Cherokee", Some("us(chr)"), Some("chr")),
            ]
        );
        assert_eq!(signals.try_recv(), Ok(()));
        assert!(signals.try_recv().is_err(), "the write before `keyboard` started sent nothing");
    }

    #[test]
    #[ignore = "run by every_niri_write_sends_its_action_as_one_json_line"]
    fn niri_writes_child() {
        crate::compositor::test_support::writes_child(|| {
            Niri.focus_workspace("5");
            Niri.focus_window("7");
            Niri.close_window("7");
            Niri.move_window("7", "5");
            Niri.switch_layout(2);
            Niri.switch_layout(256);
            Niri.move_window_to_index("7", 2);
            // Floating, then unknown: neither may move the focused column in its place.
            Niri.move_window_to_index("8", 2);
            Niri.move_window_to_index("9", 2);
            // Its focus is refused, so no move either.
            Niri.move_window_to_index("6", 2);
            Niri.set_floating("7", true);
            Niri.set_floating("7", false);
            Niri.move_workspace_to_index("5", 1);
            Niri.set_overview(true);
            Niri.set_overview(false);
            Niri.focus_window("x");
            Niri.toggle_special("magic");
            Niri.set_fullscreen("7", true);
            Niri.set_fullscreen("7", false);
            Niri.set_maximized("7", true);
            Niri.set_maximized("7", false);
            Niri.redraw_all();
        });
    }

    /// The lines are niri's `Request::Action` wire form, written out by hand from `niri-ipc`'s
    /// externally tagged enums.
    #[test]
    fn every_niri_write_sends_its_action_as_one_json_line() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("niri.sock");
        let (requests, _) = crate::compositor::test_support::run_writes(
            "compositor::niri::tests::niri_writes_child",
            &socket,
            &[(niri_ipc::socket::SOCKET_PATH_ENV, socket.as_os_str())],
            crate::compositor::test_support::read_line,
            |request| {
                if request == b"{\"Action\":{\"FocusWindow\":{\"id\":6}}}\n" {
                    return b"{\"Err\":\"no such action\"}\n".to_vec();
                }
                if request != b"\"Windows\"\n" {
                    return b"{\"Ok\":\"Handled\"}\n".to_vec();
                }
                let mut floating = window(8, "", "", true, true);
                floating.layout.pos_in_scrolling_layout = None;
                let windows = vec![window(6, "", "", false, false), window(7, "", "", false, false), floating];
                let reply: niri_ipc::Reply = Ok(niri_ipc::Response::Windows(windows));
                (serde_json::to_string(&reply).unwrap() + "\n").into_bytes()
            },
            &[
                "switch_layout index 256 is out of range for niri",
                r#""x" is not a niri window id"#,
                r#"toggle_special("magic") is not supported"#,
                "window 8 is in no column",
                "window 9 is in no column",
                "niri refused FocusWindow { id: 6 }: no such action",
            ],
        );

        assert_eq!(
            requests,
            [
                "{\"Action\":{\"FocusWorkspace\":{\"reference\":{\"Id\":5},\"skip_animation\":false}}}\n",
                "{\"Action\":{\"FocusWindow\":{\"id\":7}}}\n",
                "{\"Action\":{\"CloseWindow\":{\"id\":7}}}\n",
                "{\"Action\":{\"MoveWindowToWorkspace\":{\"window_id\":7,\"reference\":{\"Id\":5},\"focus\":false}}}\n",
                "{\"Action\":{\"SwitchLayout\":{\"layout\":{\"Index\":2}}}}\n",
                "\"Windows\"\n",
                "{\"Action\":{\"FocusWindow\":{\"id\":7}}}\n",
                "{\"Action\":{\"MoveColumnToIndex\":{\"index\":2,\"focus\":true}}}\n",
                "\"Windows\"\n",
                "\"Windows\"\n",
                "\"Windows\"\n",
                "{\"Action\":{\"FocusWindow\":{\"id\":6}}}\n",
                "{\"Action\":{\"MoveWindowToFloating\":{\"id\":7}}}\n",
                "{\"Action\":{\"MoveWindowToTiling\":{\"id\":7}}}\n",
                "{\"Action\":{\"MoveWorkspaceToIndex\":{\"index\":1,\"reference\":{\"Id\":5}}}}\n",
                "{\"Action\":{\"OpenOverview\":{}}}\n",
                "{\"Action\":{\"CloseOverview\":{}}}\n",
                "{\"Action\":{\"SetWindowFullscreen\":{\"id\":7}}}\n",
                "{\"Action\":{\"UnsetWindowFullscreen\":{\"id\":7}}}\n",
                "{\"Action\":{\"SetWindowMaximizedToEdges\":{\"id\":7}}}\n",
                "{\"Action\":{\"UnsetWindowMaximizedToEdges\":{\"id\":7}}}\n",
                "{\"Action\":{\"ForceSendFrameCallbacks\":{}}}\n",
            ]
        );
    }

    #[test]
    fn a_screen_change_is_one_request_per_setting_and_an_unlisted_mode_a_custom_one() {
        use crate::capabilities::outputs::Mode;
        let (listed, custom) =
            (Mode { width: 1920, height: 1080, refresh: 59_940 }, Mode { width: 2560, height: 1440, refresh: 75_000 });
        let head = Head { name: "a\"b".into(), modes: vec![listed], ..Head::default() };
        let sent = |change| {
            let requests = output_requests(&head, change).into_iter();
            requests.map(|request| serde_json::to_value(request).unwrap()["Output"].take()).collect::<Vec<_>>()
        };
        let all = Change { mode: Some(listed), scale: Some(1.5), enabled: Some(true) };
        let specific = serde_json::json!({ "width": 1920, "height": 1080, "refresh": 59.94 });
        assert_eq!(
            sent(all),
            [
                serde_json::json!({ "Mode": { "mode": { "Specific": specific } } }),
                serde_json::json!({ "Scale": { "scale": { "Specific": 1.5 } } }),
                serde_json::json!("On"),
            ]
            .map(|action| serde_json::json!({ "output": "a\"b", "action": action }))
        );
        let unlisted = sent(Change { mode: Some(custom), ..Change::default() });
        assert_eq!(unlisted[0]["action"]["CustomMode"]["mode"]["refresh"], 75.0);
        let virtual_mode = sent(Change { mode: Some(Mode { refresh: 0, ..custom }), ..Change::default() });
        assert!(virtual_mode[0]["action"]["CustomMode"]["mode"]["refresh"].is_null(), "0 Hz is none");
        assert_eq!(sent(Change { enabled: Some(false), ..Change::default() })[0]["action"], "Off");
    }
}
