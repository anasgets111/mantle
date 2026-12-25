//! sway, reached over `$SWAYSOCK` (i3-compatible IPC).
//!
//! The only file that knows sway's JSON for workspaces, the tree and inputs. `workspaces/controller.rs`
//! owns payload, reduction and publish in terms of `WorkspaceRow`/`FocusedWindow`; this maps
//! sway's replies and drives the loop. A workspace's `id` is its name: sway focuses and moves by
//! name, and a numeric id would not survive a rename or reorder.

use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use serde::Deserialize;
use shared::state::windows::{join_id, native_id};
use shared::{debug, warn};

use super::{
    Compositor, End, OutputsDone, Sinks, again, client_pid, connect, focused_window, keep_following, lost,
    plain_connector, run_in_order, socket_var,
};
use crate::capabilities::RETRY_FIRST;
use crate::capabilities::keyboard::controller::LayoutSink;
use crate::capabilities::outputs::{Change, Head, Outcome};
use crate::capabilities::windows::controller::{StatePublisher as WindowsPublisher, WindowEntry};
use crate::capabilities::workspaces::controller::{StatePublisher, WorkspaceRow};

const EVENT_WORKSPACE: u32 = 1 << 31;
const EVENT_INPUT: u32 = (1 << 31) | 21;

/// `GET_WORKSPACES` entry (`ipc_json_describe_workspace`, `ipc-server.c`).
#[derive(Debug, Deserialize)]
struct SwayWorkspace {
    name: String,
    /// `-1` when the name does not start with a number.
    num: i64,
    output: Option<String>,
    #[serde(default)]
    visible: bool,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    urgent: bool,
}

/// `GET_TREE` node (`ipc_json_describe_node`); only the fields windows need.
#[derive(Debug, Deserialize)]
struct Node {
    id: u64,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    urgent: bool,
    /// Views only.
    #[serde(default)]
    pid: i64,
    app_id: Option<String>,
    /// sway 1.11 and later.
    foreign_toplevel_identifier: Option<String>,
    window_properties: Option<WindowProperties>,
    #[serde(default)]
    fullscreen_mode: u8,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
}

/// Xwayland windows have no `app_id`; their class stands in.
#[derive(Debug, Deserialize)]
struct WindowProperties {
    class: Option<String>,
}

/// Scratchpad windows live here, on the `__i3` output.
const SCRATCH: &str = "__i3_scratch";

/// Every view in tree order; floating is inherited by a floating container's children.
fn collect_windows(
    node: &Node,
    output: Option<&str>,
    workspace: Option<&str>,
    floating: bool,
    out: &mut Vec<WindowEntry>,
) {
    let (mut output, mut workspace) = (output, workspace);
    match node.kind.as_str() {
        "output" => output = node.name.as_deref().filter(|name| *name != "__i3"),
        "workspace" => workspace = node.name.as_deref().filter(|name| *name != SCRATCH),
        _ => {}
    }
    let floating = floating || node.kind == "floating_con";
    let is_view =
        matches!(node.kind.as_str(), "con" | "floating_con") && node.nodes.is_empty() && node.floating_nodes.is_empty();
    if is_view {
        let app_id = node
            .app_id
            .clone()
            .or_else(|| node.window_properties.as_ref().and_then(|props| props.class.clone()))
            .unwrap_or_default();
        out.push(WindowEntry {
            id: join_id(node.id, node.foreign_toplevel_identifier.as_deref()),
            title: node.name.clone().unwrap_or_default(),
            app_id,
            workspace_id: workspace.map(str::to_string),
            output: workspace.and(output).map(str::to_string),
            focused: node.focused,
            floating: Some(floating),
            fullscreen: Some(node.fullscreen_mode != 0),
            minimized: None,
            maximized: None,
            column: None,
            tile: None,
            pid: client_pid(node.pid),
            urgent: node.urgent,
        });
    }
    for child in node.nodes.iter().chain(&node.floating_nodes) {
        collect_windows(child, output, workspace, floating, out);
    }
}

fn parse_windows(json: &[u8]) -> serde_json::Result<Vec<WindowEntry>> {
    let root: Node = serde_json::from_slice(json)?;
    let mut windows = Vec::new();
    collect_windows(&root, None, None, false, &mut windows);
    Ok(windows)
}

/// `populated`/`app_id` (ADR-0117): the focused window on the workspace, else the first in tree order.
fn workspace_rows(workspaces: &[SwayWorkspace], windows: &[WindowEntry]) -> Vec<WorkspaceRow> {
    workspaces
        .iter()
        .map(|workspace| {
            let standing = windows
                .iter()
                .filter(|window| window.workspace_id.as_deref() == Some(workspace.name.as_str()))
                .min_by_key(|window| !window.focused);
            WorkspaceRow {
                id: workspace.name.clone(),
                number: u32::try_from(workspace.num).ok(),
                name: Some(workspace.name.clone()),
                output: workspace.output.clone().filter(|output| !output.is_empty()),
                is_active: workspace.visible,
                is_focused: workspace.focused,
                populated: standing.is_some(),
                app_id: standing.map(|w| w.app_id.clone()).filter(|id| !id.is_empty()),
                window_id: standing.map(|w| w.id.clone()),
                urgent: workspace.urgent,
            }
        })
        .collect()
}

/// Re-reads workspaces and the tree on fresh connections and publishes. `false` once nobody listens.
fn refresh(
    path: &Path,
    publisher: &mut StatePublisher,
    windows_publisher: &mut WindowsPublisher,
) -> std::io::Result<bool> {
    let workspaces: Vec<SwayWorkspace> =
        serde_json::from_slice(&again(|| sway_request(path, SWAY_GET_WORKSPACES, ""))?)
            .map_err(std::io::Error::other)?;
    let windows = parse_windows(&again(|| sway_request(path, SWAY_GET_TREE, ""))?).map_err(std::io::Error::other)?;
    let rows = workspace_rows(&workspaces, &windows);
    let workspaces_alive = publisher.publish(&rows, focused_window(&windows).as_ref(), None, None);
    let windows_alive = windows_publisher.publish(windows);
    Ok(workspaces_alive || windows_alive)
}

/// Connects and subscribes; a refusal is an error so [`keep_following`] retries.
fn subscribe(path: &Path) -> std::io::Result<UnixStream> {
    let mut stream = connect(path)?;
    sway_write(&mut stream, SWAY_SUBSCRIBE, br#"["workspace","window","input"]"#)?;
    let (_, reply) = sway_read(&mut stream)?;
    if serde_json::from_slice::<serde_json::Value>(&reply).map_err(std::io::Error::other)?["success"] != true {
        return Err(std::io::Error::other("sway refused the subscription"));
    }
    stream.set_read_timeout(None)?;
    Ok(stream)
}

/// What one burst of events asks for.
#[derive(Debug, PartialEq)]
struct Burst {
    rows: bool,
    layout: bool,
    /// sway re-read its config, which resets every screen.
    reload: bool,
}

/// Whether `buffered` holds a whole frame (14-byte header, then the payload it announces).
fn frame_buffered(buffered: &[u8]) -> bool {
    buffered.len() >= 14
        && buffered.len() - 14 >= u32::from_ne_bytes(buffered[6..10].try_into().expect("4 bytes")) as usize
}

/// Blocks for one event, then takes every whole frame already buffered.
fn read_burst<R: Read>(reader: &mut BufReader<R>) -> std::io::Result<Burst> {
    let mut burst = Burst { rows: false, layout: false, reload: false };
    loop {
        match sway_read(reader)? {
            (EVENT_INPUT, _) => burst.layout = true,
            (EVENT_WORKSPACE, event) => {
                let event = serde_json::from_slice::<serde_json::Value>(&event);
                burst.reload |= event.is_ok_and(|event| event["change"] == "reload");
                burst.rows = true;
            }
            _ => burst.rows = true,
        }
        if !frame_buffered(reader.buffer()) {
            return Ok(burst);
        }
    }
}

fn follow(stream: UnixStream, path: &Path, sinks: &mut Sinks) -> End {
    let mut reader = BufReader::new(stream);
    sinks.keyboard.read_sway(path);
    let mut burst = Burst { rows: true, layout: false, reload: false };
    let err = loop {
        if burst.rows {
            match refresh(path, &mut sinks.workspaces, &mut sinks.windows) {
                Ok(true) => {}
                Ok(false) => return End::Unwanted,
                Err(err) => break err,
            }
        }
        if burst.layout {
            sinks.keyboard.read_sway(path);
        }
        if burst.reload {
            sinks.reloads.ring();
        }
        match read_burst(&mut reader) {
            Ok(next) => burst = next,
            Err(err) => break err,
        }
    };
    warn!("sway connection lost: {err}");
    lost(sinks, None)
}

/// Words sway's `workspace` and `move` read as relative targets even when quoted (`strcasecmp`).
const KEYWORDS: &[&str] =
    &["number", "next", "prev", "next_on_output", "prev_on_output", "back_and_forth", "current", "output", "gaps"];

/// `"name"` for a command line. `execute_command` strips quotes without unescaping, and expands
/// `$var`, so a name holding `"`, `\` or `$` cannot be sent faithfully.
/// ponytail: such names, sway's keywords and `--flags` cannot be targeted; sway offers no escape.
fn quoted_workspace(name: &str) -> Option<String> {
    let keyword = KEYWORDS.iter().any(|word| name.eq_ignore_ascii_case(word));
    if name.is_empty() || keyword || name.starts_with("--") || name.contains(['"', '\\', '$']) {
        warn!("{name:?} cannot be addressed in a sway command; ignored");
        return None;
    }
    Some(format!("\"{name}\""))
}

/// `[con_id=N]` criteria; the id is parsed so a caller's string cannot add commands.
fn criteria(id: &str) -> Option<String> {
    let parsed = native_id(id).parse::<u64>().ok().map(|id| format!("[con_id={id}]"));
    if parsed.is_none() {
        debug!("{id:?} is not a sway window id; ignored");
    }
    parsed
}

/// `--no-auto-back-and-forth` keeps a user's `workspace_auto_back_and_forth` from undoing a focus.
fn focus_workspace_command(id: &str) -> Option<String> {
    Some(format!("workspace --no-auto-back-and-forth {}", quoted_workspace(id)?))
}

fn window_command(id: &str, action: &str) -> Option<String> {
    Some(format!("{} {action}", criteria(id)?))
}

fn move_command(id: &str, workspace_id: &str) -> Option<String> {
    window_command(
        id,
        &format!("move --no-auto-back-and-forth container to workspace {}", quoted_workspace(workspace_id)?),
    )
}

/// sway merges it into the user's settings for that screen. Over wlr-output-management it would also pin
/// the position of every other screen.
fn output_command(head: &Head, change: Change) -> Option<String> {
    if !plain_connector(&head.name) {
        return None;
    }
    let mut command = format!("output \"{}\"", head.name);
    if let Some(enabled) = change.enabled {
        command += if enabled { " enable" } else { " disable" };
    }
    if let Some(mode) = change.mode {
        let custom = if head.modes.contains(&mode) { "" } else { "--custom " };
        let unit = if mode.refresh > 0 { "Hz" } else { "" };
        command += &format!(" mode {custom}{mode}{unit}");
    }
    if let Some(scale) = change.scale {
        command += &format!(" scale {scale}");
    }
    Some(command)
}

fn send(command: Option<String>, capability: &'static str) {
    if let Some(command) = command {
        sway_command(command, capability);
    }
}

const SWAY_RUN_COMMAND: u32 = 0;
const SWAY_GET_WORKSPACES: u32 = 1;
const SWAY_SUBSCRIBE: u32 = 2;
const SWAY_GET_TREE: u32 = 4;
const SWAY_GET_INPUTS: u32 = 100;
const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";
/// Far above a real `GET_TREE`; a corrupt length must not allocate gigabytes.
const SWAY_MAX_PAYLOAD: usize = 64 << 20;

/// Writes one i3-ipc frame.
fn sway_write(stream: &mut impl Write, kind: u32, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(SWAY_MAGIC);
    frame.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    frame.extend_from_slice(&kind.to_ne_bytes());
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

/// Reads one frame as `(type, payload)`.
fn sway_read(stream: &mut impl Read) -> std::io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 14];
    stream.read_exact(&mut header)?;
    if &header[..6] != SWAY_MAGIC {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "sway frame lacks the i3-ipc magic"));
    }
    let len = u32::from_ne_bytes(header[6..10].try_into().expect("4 bytes")) as usize;
    let kind = u32::from_ne_bytes(header[10..14].try_into().expect("4 bytes"));
    if len > SWAY_MAX_PAYLOAD {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("sway frame of {len} bytes")));
    }
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload)?;
    Ok((kind, payload))
}

/// One request on a fresh connection; the first frame back is the reply, made valid UTF-8: sway
/// copies a client's title bytes into its JSON as they are, and serde refuses the whole reply over one.
fn sway_request(socket_path: &Path, kind: u32, payload: &str) -> std::io::Result<Vec<u8>> {
    let mut stream = connect(socket_path)?;
    sway_write(&mut stream, kind, payload.as_bytes())?;
    Ok(String::from_utf8_lossy_owned(sway_read(&mut stream)?.1).into_bytes())
}

/// One `RUN_COMMAND` on the shared action thread; sway answers `[{"success":bool,"error":..}]`.
fn sway_command(command: String, capability: &'static str) {
    sway_command_then(command, capability, |_| {});
}

/// [`sway_command`], then `done` with whether sway took all of it.
fn sway_command_then(command: String, capability: &'static str, done: impl FnOnce(bool) + Send + 'static) {
    run_in_order(move || {
        let Some(path) = socket_var("SWAYSOCK") else {
            debug!("{capability}: SWAYSOCK is unset; sway `{command}` ignored");
            return done(false);
        };
        match sway_request(&path, SWAY_RUN_COMMAND, &command) {
            Ok(reply) => match serde_json::from_slice::<Vec<serde_json::Value>>(&reply) {
                Ok(results) if results.iter().all(|r| r["success"] == true) => {
                    debug!(2; "{capability}: sway command `{command}` succeeded");
                    return done(true);
                }
                _ => debug!("{capability}: sway refused `{command}`: {}", String::from_utf8_lossy(&reply)),
            },
            Err(err) => debug!("{capability}: sway `{command}` request failed: {err}"),
        }
        done(false);
    });
}

impl LayoutSink {
    /// One `GET_INPUTS` read, on sway's `input` events and once at reader start.
    fn read_sway(&self, socket_path: &Path) {
        let reply = match again(|| sway_request(socket_path, SWAY_GET_INPUTS, "")) {
            Ok(reply) => reply,
            Err(err) => return debug!("sway `GET_INPUTS` request failed; layout not updated this round: {err}"),
        };
        match parse_sway_inputs(&reply) {
            Some((name, index, names)) => self.write_named(&name, index, Some(&names)),
            None => debug!("sway `GET_INPUTS` reply held no keyboard with layouts; layout not updated this round"),
        }
    }
}

/// `(active layout, index, every layout)` of the first sway keyboard that reports layouts; sway lists
/// every keyboard device and gives no "typed on last" marker.
fn parse_sway_inputs(json: &[u8]) -> Option<(String, u32, Vec<String>)> {
    #[derive(Deserialize)]
    struct Input {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        // A layout xkb cannot name is `null` (ipc_json_describe_input).
        xkb_layout_names: Vec<Option<String>>,
        xkb_active_layout_name: Option<String>,
        #[serde(default)]
        xkb_active_layout_index: u32,
    }
    let inputs: Vec<Input> =
        serde_json::from_slice(json).inspect_err(|err| debug!("sway `GET_INPUTS` reply did not parse: {err}")).ok()?;
    let keyboard = inputs.into_iter().find(|input| input.kind == "keyboard" && !input.xkb_layout_names.is_empty())?;
    let name = keyboard
        .xkb_active_layout_name
        .or_else(|| keyboard.xkb_layout_names.get(keyboard.xkb_active_layout_index as usize).cloned().flatten())
        .unwrap_or_default();
    let names = keyboard.xkb_layout_names.into_iter().map(Option::unwrap_or_default).collect();
    Some((name, keyboard.xkb_active_layout_index, names))
}

/// sway over `$SWAYSOCK`.
pub struct Sway;

impl Compositor for Sway {
    /// Runs [`keep_following`] on an OS thread; also drives `mantle.windows` and `keyboard`'s layout.
    fn spawn_reader(&self, mut sinks: Sinks) {
        let Some(path) = socket_var("SWAYSOCK") else {
            return debug!("SWAYSOCK is unset or empty; workspace and window reporting disabled for this run");
        };
        std::thread::spawn(move || {
            keep_following("sway", RETRY_FIRST, || subscribe(&path), |stream| follow(stream, &path, &mut sinks));
        });
    }

    fn announces_reload(&self) -> bool {
        true
    }

    fn apply_outputs(&self, heads: &[Head], changes: &[(String, Change)], done: OutputsDone) -> bool {
        // One command, so sway arranges the screens once.
        let commands = changes.iter().filter_map(|(name, change)| {
            let head = heads.iter().find(|head| head.name == *name)?;
            output_command(head, *change)
        });
        let commands = commands.collect::<Vec<_>>().join("; ");
        if commands.is_empty() {
            done(Outcome::Refused);
        } else {
            sway_command_then(commands, "outputs", |ok| done(if ok { Outcome::Handled } else { Outcome::Refused }));
        }
        true
    }

    /// `workspaces:focus(id)`; sway creates a workspace it does not have.
    fn focus_workspace(&self, id: &str) {
        send(focus_workspace_command(id), "workspaces");
    }

    fn focus_window(&self, id: &str) {
        send(window_command(id, "focus"), "windows");
    }

    fn close_window(&self, id: &str) {
        send(window_command(id, "kill"), "windows");
    }

    /// Explicit `enable`/`disable`, so unlike a toggle it needs no read of the current state.
    fn set_fullscreen(&self, id: &str, fullscreen: bool, _current: Option<bool>) {
        send(window_command(id, if fullscreen { "fullscreen enable" } else { "fullscreen disable" }), "windows");
    }

    fn set_floating(&self, id: &str, floating: bool) {
        send(window_command(id, if floating { "floating enable" } else { "floating disable" }), "windows");
    }

    fn move_window(&self, id: &str, workspace_id: &str) {
        send(move_command(id, workspace_id), "windows");
    }

    /// `input type:keyboard xkb_switch_layout <index>` over sway's IPC.
    fn switch_layout(&self, index: usize) {
        sway_command(format!("input type:keyboard xkb_switch_layout {index}"), "keyboard");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::keyboard::xkb::tests::{FIXTURE, layout};

    use std::sync::{Arc, Mutex};

    // Shapes follow `ipc_json_describe_workspace`/`_node`/`_view` and `ipc-server.c` get_workspaces.
    const WORKSPACES: &str = r#"[
        {"id":3,"type":"workspace","name":"1:web","num":1,"output":"eDP-1","visible":true,"focused":true,"urgent":false,"nodes":[],"floating_nodes":[]},
        {"id":4,"type":"workspace","name":"scratch \"x\"","num":-1,"output":"eDP-1","visible":false,"focused":false,"urgent":true},
        {"id":5,"type":"workspace","name":"2","num":2,"output":"DP-2","visible":true,"focused":false,"urgent":false}
    ]"#;

    const TREE: &str = r#"{"id":1,"type":"root","name":"root","nodes":[
      {"id":9,"type":"output","name":"__i3","nodes":[{"id":10,"type":"workspace","name":"__i3_scratch","nodes":[],
        "floating_nodes":[{"id":40,"type":"floating_con","name":"hidden","app_id":"pavucontrol","fullscreen_mode":0,"focused":false,"urgent":false,"nodes":[],"floating_nodes":[]}]}]},
      {"id":2,"type":"output","name":"eDP-1","nodes":[
        {"id":3,"type":"workspace","name":"1:web","nodes":[
          {"id":20,"type":"con","name":null,"nodes":[
            {"id":21,"foreign_toplevel_identifier":"7f3a","pid":812,"type":"con","name":"Docs","app_id":"firefox","fullscreen_mode":0,"focused":false,"urgent":false,"nodes":[],"floating_nodes":[]},
            {"id":22,"foreign_toplevel_identifier":"7f3b","type":"con","name":"term","app_id":"kitty","fullscreen_mode":0,"focused":true,"urgent":false,"nodes":[],"floating_nodes":[]}
          ],"floating_nodes":[]}],
         "floating_nodes":[
          {"id":23,"type":"floating_con","name":"calc","app_id":null,"window_properties":{"class":"Qalculate","instance":"q"},"fullscreen_mode":0,"focused":false,"urgent":true,"nodes":[],"floating_nodes":[]}]},
        {"id":4,"type":"workspace","name":"scratch \"x\"","nodes":[],"floating_nodes":[]}]},
      {"id":6,"type":"output","name":"DP-2","nodes":[
        {"id":5,"type":"workspace","name":"2","nodes":[
          {"id":30,"foreign_toplevel_identifier":null,"type":"con","name":"movie","app_id":"mpv","fullscreen_mode":1,"focused":false,"urgent":false,"nodes":[],"floating_nodes":[]}],
         "floating_nodes":[]}]}
    ],"floating_nodes":[]}"#;

    #[test]
    fn the_tree_yields_every_view_with_its_workspace_output_floating_and_fullscreen() {
        let windows = parse_windows(TREE.as_bytes()).unwrap();

        let summary: Vec<_> = windows
            .iter()
            .map(|w| {
                (
                    w.id.as_str(),
                    w.app_id.as_str(),
                    w.workspace_id.as_deref(),
                    w.output.as_deref(),
                    w.floating,
                    w.fullscreen,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("40:", "pavucontrol", None, None, Some(true), Some(false)),
                ("21:7f3a", "firefox", Some("1:web"), Some("eDP-1"), Some(false), Some(false)),
                ("22:7f3b", "kitty", Some("1:web"), Some("eDP-1"), Some(false), Some(false)),
                ("23:", "Qalculate", Some("1:web"), Some("eDP-1"), Some(true), Some(false)),
                ("30:", "mpv", Some("2"), Some("DP-2"), Some(false), Some(true)),
            ]
        );
        assert!(windows[3].urgent && windows[2].focused);
        assert_eq!((windows[1].pid, windows[2].pid), (Some(812), None));
        assert_eq!((windows[1].column, windows[1].tile), (None, None));
        assert_eq!(focused_window(&windows).unwrap().app_id, "kitty");
    }

    #[test]
    fn workspace_rows_use_the_name_as_id_and_pick_the_focused_window_as_standing() {
        let workspaces: Vec<SwayWorkspace> = serde_json::from_str(WORKSPACES).unwrap();
        let rows = workspace_rows(&workspaces, &parse_windows(TREE.as_bytes()).unwrap());

        assert_eq!(rows[0].id, "1:web");
        assert_eq!((rows[0].number, rows[1].number), (Some(1), None));
        assert!(rows[0].is_active && rows[0].is_focused && rows[0].populated);
        assert_eq!((rows[0].app_id.as_deref(), rows[0].window_id.as_deref()), (Some("kitty"), Some("22:7f3b")));
        assert!(!rows[1].populated && rows[1].urgent);
        assert_eq!(rows[2].output.as_deref(), Some("DP-2"));
    }

    #[test]
    fn follow_subscribes_publishes_from_replies_and_refreshes_on_an_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sway.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let mut subscription = None;
            let mut subscribed_to = Vec::new();
            // connect, inputs, workspaces, tree, then the same three reads after the events.
            for _ in 0..7 {
                let (mut conn, _) = listener.accept().unwrap();
                let (kind, payload) = sway_read(&mut conn).unwrap();
                let reply: &[u8] = match kind {
                    SWAY_SUBSCRIBE => {
                        subscribed_to = payload;
                        br#"{"success":true}"#
                    }
                    SWAY_GET_WORKSPACES => WORKSPACES.as_bytes(),
                    SWAY_GET_TREE => TREE.as_bytes(),
                    SWAY_GET_INPUTS => br#"[{"name":"kbd","type":"keyboard","xkb_layout_names":["English (US)",null],"xkb_active_layout_index":0,"xkb_active_layout_name":"English (US)"}]"#,
                    other => panic!("unexpected request {other}"),
                };
                sway_write(&mut conn, kind, reply).unwrap();
                if kind == SWAY_SUBSCRIBE {
                    // One write, so one burst.
                    let mut events = Vec::new();
                    for (kind, change) in [(3, "title"), (21, "xkb_layout"), (0, "reload")] {
                        let event = format!(r#"{{"change":"{change}"}}"#);
                        sway_write(&mut events, 0x8000_0000 | kind, event.as_bytes()).unwrap();
                    }
                    conn.write_all(&events).unwrap();
                    subscription = Some(conn);
                }
            }
            drop(subscription);
            subscribed_to
        });

        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let (win_tx, _win_rx) = tokio::sync::mpsc::unbounded_channel();
        let ws_state = Arc::new(Mutex::new(Default::default()));
        let workspaces = StatePublisher::new(Arc::clone(&ws_state), ws_tx, crate::compositor::CompositorKind::Sway);
        let windows_publisher = WindowsPublisher::new(Arc::default(), win_tx, "sway");
        let keyboard = LayoutSink::new(Path::new(FIXTURE));

        let (bell, rung) = (crate::compositor::ReloadBell::default(), Arc::new(Mutex::new(0)));
        let count = Arc::clone(&rung);
        bell.answer(move || *count.lock().unwrap() += 1);
        let stream = subscribe(&path).unwrap();
        let mut sinks = Sinks { workspaces, windows: windows_publisher, keyboard, reloads: bell };
        let end = follow(stream, &path, &mut sinks);

        assert_eq!(end, End::Lost);
        assert_eq!(*rung.lock().unwrap(), 1);
        let subscribed = server.join().unwrap();
        assert_eq!(subscribed, br#"["workspace","window","input"]"#);
        assert!(ws_rx.try_recv().is_ok(), "the first read published workspaces");
        let state = sinks.keyboard.state.lock().unwrap().clone();
        assert_eq!((state.active_layout.as_str(), state.layout_count), ("English (US)", 2));
        assert_eq!(
            (state.active_layout_code.as_deref(), state.active_layout_short.as_deref()),
            (Some("us"), Some("en"))
        );
        assert_eq!(state.layouts.unwrap(), [layout("English (US)", Some("us"), Some("en")), layout("", None, None)]);
    }

    #[test]
    fn a_sway_frame_announcing_more_than_the_cap_is_rejected_before_allocating() {
        let mut frame = b"i3-ipc".to_vec();
        frame.extend_from_slice(&u32::MAX.to_ne_bytes());
        frame.extend_from_slice(&4u32.to_ne_bytes());

        assert_eq!(sway_read(&mut frame.as_slice()).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }

    /// sway copies a client's title bytes into its JSON as they are, so one Latin-1 title must not
    /// fail the whole reply.
    #[test]
    fn a_sway_request_reads_the_first_frame_the_server_answers_with() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sway.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let asked = sway_read(&mut conn).unwrap();
            sway_write(&mut conn, asked.0, b"[\"caf\xe9\"]").unwrap();
            asked
        });

        let reply = sway_request(&path, SWAY_GET_WORKSPACES, "").unwrap();

        assert_eq!(serde_json::from_slice::<Vec<String>>(&reply).unwrap(), ["caf\u{FFFD}"]);
        assert_eq!(server.join().unwrap(), (SWAY_GET_WORKSPACES, Vec::new()));
    }

    #[test]
    fn parse_sway_inputs_takes_the_first_keyboard_with_layouts_and_names_the_active_one_from_the_list() {
        let json = br#"[
            {"identifier":"1:1:Power_Button","name":"Power Button","type":"keyboard","xkb_layout_names":[],"xkb_active_layout_index":0},
            {"identifier":"1133:16495:Mouse","name":"Mouse","type":"pointer","libinput":{}},
            {"identifier":"1:1:AT","name":"AT keyboard","type":"keyboard","xkb_active_layout_name":null,
             "xkb_layout_names":["English (US)",null],"xkb_active_layout_index":1}
        ]"#;

        assert_eq!(parse_sway_inputs(json), Some((String::new(), 1, vec!["English (US)".to_string(), String::new()])));
        assert_eq!(parse_sway_inputs(b"[]"), None);
        assert_eq!(parse_sway_inputs(b"not json"), None);

        // A null active name falls back to the layout list.
        let json = br#"[{"type":"keyboard","xkb_layout_names":["English (US)","Arabic (Egypt)"],
            "xkb_active_layout_index":1,"xkb_active_layout_name":null}]"#;

        assert_eq!(
            parse_sway_inputs(json),
            Some(("Arabic (Egypt)".to_string(), 1, vec!["English (US)".to_string(), "Arabic (Egypt)".to_string()]))
        );
    }

    #[test]
    #[ignore = "run by every_sway_write_sends_its_command_and_logs_sways_verdict"]
    fn sway_writes_child() {
        crate::compositor::test_support::writes_child(|| {
            Sway.focus_workspace("2");
            Sway.focus_window("7:7f3a");
            Sway.close_window("7:");
            Sway.set_fullscreen("7", true, Some(true));
            Sway.set_fullscreen("7", false, Some(false));
            Sway.set_floating("7", true);
            Sway.set_floating("7", false);
            Sway.move_window("7:7f3a", "web");
            Sway.switch_layout(1);
            Sway.focus_window("x");
            Sway.set_maximized("7", true, None);
            Sway.toggle_special("scratch");
            Sway.move_window_to_index("7", 1);
            Sway.move_workspace_to_index("2", 1);
            Sway.set_overview(true);
            use crate::capabilities::outputs::Mode;
            let mode = Mode { width: 1920, height: 1080, refresh: 59_940 };
            let heads = ["DP-1", "HEADLESS-1", "a\"; exec id; output \"b", "a b"].map(|name| Head {
                name: name.into(),
                modes: if name == "DP-1" { vec![mode] } else { Vec::new() },
                ..Head::default()
            });
            let all = Change { mode: Some(mode), scale: Some(1.25), enabled: Some(true) };
            let off = Change { enabled: Some(false), ..Change::default() };
            let bare = Change { mode: Some(Mode { refresh: 0, ..mode }), ..all };
            let changes = [("DP-1", all), ("HEADLESS-1", bare), (&*heads[2].name, all), ("a b", all), ("DP-1", off)];
            let changes = changes.map(|(name, change)| (name.to_string(), change));
            let (answers, outcomes) = std::sync::mpsc::channel();
            for changes in [&changes[..], &changes[2..4]] {
                let answers = answers.clone();
                assert!(Sway.apply_outputs(&heads, changes, Box::new(move |outcome| answers.send(outcome).unwrap())));
            }
            let outcomes = [(); 2].map(|()| outcomes.recv().unwrap());
            assert!(outcomes.contains(&Outcome::Handled) && outcomes.contains(&Outcome::Refused), "{outcomes:?}");
        });
    }

    /// Each write is one `RUN_COMMAND` frame on its own connection, in call order. sway answers
    /// one result per command; any `success: false` among them is a refusal.
    #[test]
    fn every_sway_write_sends_its_command_and_logs_sways_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sway.sock");
        let (requests, log) = crate::compositor::test_support::run_writes(
            "compositor::sway::tests::sway_writes_child",
            &socket,
            &[("SWAYSOCK", socket.as_os_str())],
            |stream| {
                sway_read(stream)
                    .map(|(kind, payload)| [format!("{kind} ").into_bytes(), payload].concat())
                    .unwrap_or_default()
            },
            |request| {
                let results: &[u8] = if request.ends_with(b" kill") {
                    br#"[{"success":false,"error":"no such window"}]"#
                } else if request.ends_with(br#""web""#) {
                    br#"[{"success":true},{"success":false,"error":"half"}]"#
                } else {
                    br#"[{"success":true}]"#
                };
                let mut frame = Vec::new();
                sway_write(&mut frame, SWAY_RUN_COMMAND, results).unwrap();
                frame
            },
            &[
                r#"workspaces: sway command `workspace --no-auto-back-and-forth "2"` succeeded"#,
                "windows: sway refused `[con_id=7] kill`",
                "windows: sway refused `[con_id=7] move",
                r#"set_maximized("7", true) is not supported"#,
                r#"toggle_special("scratch") is not supported"#,
                r#"move_window_to_index("7", 1) is not supported"#,
                r#"move_workspace_to_index("2", 1) is not supported"#,
                "set_overview(true) is not supported",
            ],
        );

        assert_eq!(
            requests,
            [
                r#"0 workspace --no-auto-back-and-forth "2""#,
                "0 [con_id=7] focus",
                "0 [con_id=7] kill",
                "0 [con_id=7] fullscreen enable",
                "0 [con_id=7] fullscreen disable",
                "0 [con_id=7] floating enable",
                "0 [con_id=7] floating disable",
                r#"0 [con_id=7] move --no-auto-back-and-forth container to workspace "web""#,
                "0 input type:keyboard xkb_switch_layout 1",
                r#"0 output "DP-1" enable mode 1920x1080@59.940Hz scale 1.25; output "HEADLESS-1" enable mode --custom 1920x1080 scale 1.25; output "DP-1" disable"#,
            ]
        );
        assert!(!log.contains("refused `[con_id=7] focus`"), "a lone success is not a refusal: {log}");
    }

    /// Every other request goes unanswered.
    #[test]
    fn a_failed_read_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sway.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming().skip(1).step_by(2) {
                let mut conn = conn.unwrap();
                let (kind, _) = sway_read(&mut conn).unwrap();
                let reply = match kind {
                    SWAY_GET_WORKSPACES => WORKSPACES,
                    SWAY_GET_TREE => TREE,
                    _ => {
                        r#"[{"type":"keyboard","xkb_active_layout_name":"English (US)","xkb_layout_names":["English (US)"],"xkb_active_layout_index":0}]"#
                    }
                };
                sway_write(&mut conn, kind, reply.as_bytes()).unwrap();
            }
        });
        let (ws_tx, _ws) = tokio::sync::mpsc::unbounded_channel();
        let (win_tx, _win) = tokio::sync::mpsc::unbounded_channel();
        let mut workspaces = StatePublisher::new(Arc::default(), ws_tx, crate::compositor::CompositorKind::Sway);
        let mut windows = WindowsPublisher::new(Arc::default(), win_tx, "sway");
        assert!(refresh(&path, &mut workspaces, &mut windows).unwrap());
        let keyboard = LayoutSink::new(Path::new(FIXTURE));
        keyboard.read_sway(&path);
        assert_eq!(keyboard.state.lock().unwrap().active_layout, "English (US)");
    }
}
