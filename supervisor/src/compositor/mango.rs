//! mango, reached over `$MANGO_INSTANCE_SIGNATURE` (a Unix socket path).
//!
//! mango is dwl-style: each output has a fixed set of tags (1..=`tag_num`) and shows any subset of
//! them. Each tag becomes one workspace with id `"<output>:<tag>"`. `watch all-monitors` pushes a
//! full snapshot per change; clients come from a `get all-clients` after each one. Fixture shapes
//! come from `build_monitor_json`, `build_tags_json` and `build_client_json` in mango's
//! `src/ipc/ipc.c`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use serde::Deserialize;
use shared::state::windows::{join_id, native_id};
use shared::{debug, warn};

use super::{
    Compositor, End, client_pid, connect, focused_window, keep_following, lost, run_in_order, socket_var, toggle_needed,
};
use crate::capabilities::RETRY_FIRST;
use crate::capabilities::keyboard::controller::LayoutSink;
use crate::capabilities::windows::controller::{StatePublisher as WindowsPublisher, WindowEntry};
use crate::capabilities::workspaces::controller::{StatePublisher, WorkspaceRow};

#[derive(Deserialize)]
struct Monitors {
    monitors: Vec<Monitor>,
}

#[derive(Deserialize)]
struct Monitor {
    name: String,
    /// The monitor holding keyboard focus.
    #[serde(default)]
    active: bool,
    #[serde(default)]
    tags: Vec<Tag>,
    #[serde(default)]
    keyboardlayout: String,
}

#[derive(Deserialize)]
struct Tag {
    index: u32,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    is_urgent: bool,
    #[serde(default)]
    client_count: u32,
}

#[derive(Deserialize)]
struct Clients {
    clients: Vec<Client>,
}

/// `tags` holds 1-based tag numbers, or 0 for mango's special tag.
#[derive(Deserialize)]
struct Client {
    id: u32,
    /// mango 0.15 and later.
    foreign_toplevel_id: Option<String>,
    #[serde(default)]
    pid: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    appid: String,
    #[serde(default)]
    monitor: String,
    #[serde(default)]
    tags: Vec<u32>,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_fullscreen: bool,
    #[serde(default)]
    is_floating: bool,
    #[serde(default)]
    is_maximized: bool,
    #[serde(default)]
    is_minimized: bool,
    #[serde(default)]
    is_urgent: bool,
}

impl Client {
    fn window_id(&self) -> String {
        join_id(self.id, self.foreign_toplevel_id.as_deref())
    }
}

fn workspace_id(output: &str, tag: u32) -> String {
    format!("{output}:{tag}")
}

/// Every tag of every output. mango may show several tags at once but a payload output has one
/// active workspace, so only the lowest shown tag is `is_active`.
fn workspace_rows(monitors: &[Monitor], clients: &[Client]) -> Vec<WorkspaceRow> {
    let mut rows = Vec::new();
    for monitor in monitors {
        let active = monitor.tags.iter().filter(|tag| tag.is_active).map(|tag| tag.index).min();
        for tag in &monitor.tags {
            let standing = clients
                .iter()
                .filter(|client| client.monitor == monitor.name && client.tags.contains(&tag.index))
                .min_by_key(|client| (!client.is_focused, client.id));
            let is_active = active == Some(tag.index);
            rows.push(WorkspaceRow {
                id: workspace_id(&monitor.name, tag.index),
                number: Some(tag.index),
                name: None,
                output: Some(monitor.name.clone()),
                is_active,
                is_focused: is_active && monitor.active,
                populated: tag.client_count > 0,
                app_id: standing.map(|client| client.appid.clone()).filter(|id| !id.is_empty()),
                window_id: standing.map(Client::window_id),
                urgent: tag.is_urgent,
            });
        }
    }
    rows
}

fn window_rows(clients: &[Client]) -> Vec<WindowEntry> {
    let mut ordered: Vec<&Client> = clients.iter().collect();
    ordered.sort_by_key(|client| client.id);
    ordered
        .into_iter()
        .map(|client| {
            let output = Some(client.monitor.clone()).filter(|name| !name.is_empty());
            let tag = client.tags.iter().copied().filter(|&tag| tag > 0).min();
            WindowEntry {
                id: client.window_id(),
                title: client.title.clone(),
                app_id: client.appid.clone(),
                workspace_id: output.as_deref().zip(tag).map(|(output, tag)| workspace_id(output, tag)),
                output,
                focused: client.is_focused,
                floating: Some(client.is_floating),
                fullscreen: Some(client.is_fullscreen),
                minimized: Some(client.is_minimized),
                maximized: Some(client.is_maximized),
                column: None,
                tile: None,
                pid: client_pid(client.pid),
                urgent: client.is_urgent,
            }
        })
        .collect()
}

/// What one read of the watch stream holds.
enum Burst {
    End,
    /// Lines arrived but none was a monitor snapshot.
    Junk,
    Snapshot(Vec<Monitor>),
}

/// Blocks for one line, then takes every complete line already buffered and keeps the last
/// snapshot: mango pushes one on every arrange, title changes included, and drops a watcher that
/// falls behind.
fn read_burst<R: Read>(reader: &mut BufReader<R>) -> std::io::Result<Burst> {
    let mut burst = Burst::End;
    loop {
        let Some(line) = mango_read_line(reader, MANGO_LINE_MAX)? else { return Ok(burst) };
        burst = match serde_json::from_str(&line) {
            Ok(Monitors { monitors }) => Burst::Snapshot(monitors),
            Err(_) => {
                debug!("skipped a mango line that is not a monitor snapshot: {line}");
                match burst {
                    Burst::End => Burst::Junk,
                    kept => kept,
                }
            }
        };
        if !reader.buffer().contains(&b'\n') {
            return Ok(burst);
        }
    }
}

/// `get all-clients`, tried twice: a failure would otherwise leave the windows stale until the
/// next change.
fn read_clients(path: &Path) -> Option<Vec<Client>> {
    let read = || -> std::io::Result<Vec<Client>> {
        let reply = mango_request(path, "get all-clients")?;
        serde_json::from_str::<Clients>(&reply).map(|c| c.clients).map_err(std::io::Error::other)
    };
    read().or_else(|_| read()).map_err(|err| debug!("mango clients unreadable; skipped a round: {err}")).ok()
}

/// Folds one `watch all-monitors` stream into the published state.
/// ponytail: one `get all-clients` per burst, since mango has no client delta; a second
/// `watch all-clients` stream would save the round trip.
fn follow<R: Read>(
    mut stream: BufReader<R>,
    clients_path: &Path,
    publisher: &mut StatePublisher,
    windows_publisher: &mut WindowsPublisher,
    keyboard: &LayoutSink,
) -> End {
    let mut last_layout = None;
    loop {
        let monitors = match read_burst(&mut stream) {
            Ok(Burst::Snapshot(monitors)) => monitors,
            Ok(Burst::Junk) => continue,
            Ok(Burst::End) => break warn!("mango event stream ended"),
            Err(err) => break warn!("mango event stream failed: {err}"),
        };
        let Some(clients) = read_clients(clients_path) else { continue };
        let layout = monitors.iter().find(|monitor| monitor.active).map(|monitor| monitor.keyboardlayout.clone());
        if layout.is_some() && layout != last_layout {
            keyboard.write_named(layout.as_deref().unwrap_or_default(), 0, None);
            last_layout = layout;
        }
        let rows = workspace_rows(&monitors, &clients);
        let windows = window_rows(&clients);
        let workspaces_alive = publisher.publish(&rows, focused_window(&windows).as_ref(), None, None);
        let windows_alive = windows_publisher.publish(windows);
        if !workspaces_alive && !windows_alive {
            return End::Unwanted;
        }
    }
    keyboard.write(Default::default(), 0, None);
    lost(publisher, windows_publisher, None)
}

/// Connector names mango's monitor selector can carry. The selector is an unanchored PCRE2
/// pattern, so the name is anchored and its dots escaped; anything else (a comma or colon would
/// split the dispatch arguments) is refused rather than escaped.
fn monitor_selector(output: &str) -> Option<String> {
    let plain = !output.is_empty() && output.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    plain.then(|| format!("^{}$", output.replace('.', "\\.")))
}

/// `"<output>:<tag>"` back into its parts; the tag is the text after the last colon.
fn parse_workspace_id(id: &str) -> Option<(&str, u32)> {
    let (output, tag) = id.rsplit_once(':')?;
    let tag = tag.parse().ok().filter(|tag| (1..=31).contains(tag))?;
    Some((output, tag))
}

fn focus_command(id: &str) -> Option<String> {
    let (output, tag) = parse_workspace_id(id)?;
    Some(format!("viewcrossmon,{tag},{}", monitor_selector(output)?))
}

/// Windows are addressed by mango's numeric client id through the `client,<id>` suffix.
fn window_command(function: &str, id: &str) -> Option<String> {
    // mango reads the id as a C int and, for anything outside 1..=i32::MAX, acts on the focused window.
    Some(format!("{function} client,{}", native_id(id).parse::<i32>().ok().filter(|id| *id > 0)?))
}

fn dispatch_window(function: &str, id: &str, needed: impl FnOnce(&Path) -> bool + Send + 'static) {
    match window_command(function, id) {
        Some(command) => mango_dispatch(command, "windows", needed),
        None => debug!("{function}({id:?}) is not a mango window id; ignored"),
    }
}

/// Longest mango line read, matching the other compositor readers; a longer one is a lost stream.
const MANGO_LINE_MAX: u64 = 64 << 20;

/// Connects and sends one newline-terminated mango command. A newline inside `command` would
/// smuggle a second command, so it is refused. A `watch` keeps the stream open for more lines.
fn mango_send(socket_path: &Path, command: &str) -> std::io::Result<UnixStream> {
    if command.contains(['\n', '\r']) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "newline in a mango command"));
    }
    let mut stream = connect(socket_path)?;
    stream.write_all(format!("{command}\n").as_bytes())?;
    Ok(stream)
}

/// One line of at most `max` bytes, `None` at end of stream. Lossy: mango copies window titles
/// into its JSON raw, and a strict `read_line` would fail the stream on one that is not UTF-8.
fn mango_read_line(reader: &mut impl BufRead, max: u64) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    let read = reader.take(max).read_until(b'\n', &mut line)?;
    if read as u64 == max && line.last() != Some(&b'\n') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "mango line over the size limit"));
    }
    Ok((read > 0).then(|| String::from_utf8_lossy(&line).into_owned()))
}

/// One mango `get` or `dispatch`: a single JSON line back, then mango closes the connection.
fn mango_request(socket_path: &Path, command: &str) -> std::io::Result<String> {
    let stream = mango_send(socket_path, command)?;
    Ok(mango_read_line(&mut std::io::BufReader::new(stream), MANGO_LINE_MAX)?.unwrap_or_default())
}

/// One [`mango_run`] through [`run_in_order`], sent only if `needed` holds when its turn comes.
fn mango_dispatch(command: String, capability: &'static str, needed: impl FnOnce(&Path) -> bool + Send + 'static) {
    run_in_order(move || {
        let Some(path) = socket_var("MANGO_INSTANCE_SIGNATURE") else {
            return debug!("{capability}: MANGO_INSTANCE_SIGNATURE is unset; `{command}` ignored");
        };
        if needed(&path) {
            mango_run(&path, &command, capability);
        }
    });
}

/// A mango `dispatch`, blocking, logging a refusal (`{"error":...}`) at debug level.
fn mango_run(path: &Path, command: &str, capability: &str) {
    match mango_request(path, &format!("dispatch {command}")) {
        Ok(reply) if reply.contains("\"success\":true") => debug!(2; "{capability}: mango `{command}` succeeded"),
        Ok(reply) => debug!("{capability}: mango refused `{command}`: {}", reply.trim()),
        Err(err) => debug!("{capability}: mango `{command}` request failed: {err}"),
    }
}

/// mango over `$MANGO_INSTANCE_SIGNATURE`'s socket.
pub struct Mango;

impl Compositor for Mango {
    /// On an OS thread, so a stalled mango blocks the reader and not the caller. Also drives
    /// `mantle.windows` and `keyboard`'s layout name from the same stream.
    fn spawn_reader(
        &self,
        mut publisher: StatePublisher,
        mut windows_publisher: WindowsPublisher,
        keyboard: LayoutSink,
    ) {
        let Some(path) = socket_var("MANGO_INSTANCE_SIGNATURE") else {
            return debug!(
                "MANGO_INSTANCE_SIGNATURE is unset or empty; workspace and window reporting disabled for this run"
            );
        };
        std::thread::spawn(move || {
            keep_following(
                "mango",
                RETRY_FIRST,
                || {
                    let stream = mango_send(&path, "watch all-monitors")?;
                    stream.set_read_timeout(None)?;
                    Ok(BufReader::new(stream))
                },
                |stream| follow(stream, &path, &mut publisher, &mut windows_publisher, &keyboard),
            );
        });
    }

    /// `workspaces:focus(id)`: `viewcrossmon` focuses the output, then shows only that tag.
    fn focus_workspace(&self, id: &str) {
        match focus_command(id) {
            Some(command) => mango_dispatch(command, "workspaces", |_| true),
            None => warn!("{id:?} is not a mango workspace id; ignored"),
        }
    }

    fn focus_window(&self, id: &str) {
        dispatch_window("focusid", id, |_| true);
    }

    fn close_window(&self, id: &str) {
        dispatch_window("killclient", id, |_| true);
    }

    fn set_fullscreen(&self, id: &str, fullscreen: bool, current: Option<bool>) {
        if toggle_needed(current, fullscreen) {
            dispatch_window("togglefullscreen", id, |_| true);
        }
    }

    /// mango only toggles, so this reads the live state first: two quick calls must not undo each
    /// other. A toggle ends fullscreen or maximized and leaves the window floating, so tiling one that
    /// floats takes a second, after another read. mango ignores both while its overview is open.
    fn set_floating(&self, id: &str, floating: bool) {
        let wanted = native_id(id).to_string();
        dispatch_window("togglefloating", id, move |path| {
            let differs = || {
                let clients = read_clients(path)?;
                clients.into_iter().find(|client| client.id.to_string() == wanted && client.is_floating != floating)
            };
            let Some(client) = differs() else { return false };
            if client.is_floating && (client.is_fullscreen || client.is_maximized) {
                mango_run(path, &format!("togglefloating client,{wanted}"), "windows");
                return differs().is_some();
            }
            true
        });
    }

    /// The focused output's overview; mango does not report whether it is open.
    fn set_overview(&self, open: bool) {
        mango_dispatch(if open { "enteroverview" } else { "leaveoverview" }.to_string(), "workspaces", |_| true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::keyboard::xkb::tests::FIXTURE;
    use std::os::unix::net::UnixListener;

    // Trimmed from `get all-monitors` (`build_monitor_json`); tags 1 and 2 shown together on eDP-1.
    const MONITORS: &str = r#"{"monitors":[
        {"name":"DP-9","active":false,"keyboardlayout":"English (US)","tags":[
            {"index":1,"is_active":true,"is_urgent":false,"layout":"T","client_count":2},
            {"index":2,"is_active":false,"is_urgent":true,"layout":"T","client_count":1}]},
        {"name":"eDP-1","active":true,"keyboardlayout":"Arabic (Egypt)","tags":[
            {"index":1,"is_active":true,"is_urgent":false,"layout":"T","client_count":0},
            {"index":2,"is_active":true,"is_urgent":false,"layout":"T","client_count":1},
            {"index":3,"is_active":false,"is_urgent":false,"layout":"T","client_count":0}]}]}"#;

    // Trimmed from `get all-clients` (`build_client_json`).
    const CLIENTS: &str = r#"{"clients":[
        {"id":7,"foreign_toplevel_id":"7f3a","pid":812,"title":"vim","appid":"kitty","monitor":"DP-9","tags":[1],"is_focused":false,"is_fullscreen":false,
         "is_floating":false,"is_maximized":false,"is_minimized":false,"is_urgent":false},
        {"id":4,"foreign_toplevel_id":"7f3b","title":"Docs","appid":"firefox","monitor":"DP-9","tags":[1,2],"is_focused":false,"is_fullscreen":false,
         "is_floating":false,"is_maximized":false,"is_minimized":false,"is_urgent":true},
        {"id":9,"foreign_toplevel_id":"7f3c","title":"Player","appid":"","monitor":"eDP-1","tags":[2],"is_focused":true,"is_fullscreen":true,
         "is_floating":true,"is_maximized":false,"is_minimized":true,"is_urgent":false},
        {"id":2,"title":"Hidden","appid":"x","monitor":"eDP-1","tags":[0],"is_focused":false}]}"#;

    fn monitors() -> Vec<Monitor> {
        serde_json::from_str::<Monitors>(MONITORS).unwrap().monitors
    }

    fn clients() -> Vec<Client> {
        serde_json::from_str::<Clients>(CLIENTS).unwrap().clients
    }

    #[test]
    fn every_tag_is_a_workspace_and_the_lowest_shown_tag_is_active() {
        let rows = workspace_rows(&monitors(), &clients());
        let ids: Vec<_> = rows.iter().map(|row| (row.id.as_str(), row.is_active, row.is_focused)).collect();
        assert_eq!(
            ids,
            [
                ("DP-9:1", true, false),
                ("DP-9:2", false, false),
                ("eDP-1:1", true, true),
                ("eDP-1:2", false, false),
                ("eDP-1:3", false, false),
            ]
        );
    }

    #[test]
    fn a_tag_reports_its_population_urgency_and_standing_window() {
        let rows = workspace_rows(&monitors(), &clients());
        let tag = |id: &str| rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(
            (tag("DP-9:1").app_id.as_deref(), tag("DP-9:1").window_id.as_deref()),
            (Some("firefox"), Some("4:7f3b"))
        );
        assert!(tag("DP-9:2").urgent && tag("DP-9:2").populated);
        assert_eq!((tag("eDP-1:2").app_id.as_deref(), tag("eDP-1:2").window_id.as_deref()), (None, Some("9:7f3c")));
        assert!(!tag("eDP-1:3").populated && tag("eDP-1:3").window_id.is_none());
    }

    #[test]
    fn windows_map_their_lowest_tag_and_skip_the_special_tag() {
        let windows = window_rows(&clients());
        let ids: Vec<_> = windows.iter().map(|w| (w.id.as_str(), w.workspace_id.as_deref())).collect();
        assert_eq!(
            ids,
            [("2:", None), ("4:7f3b", Some("DP-9:1")), ("7:7f3a", Some("DP-9:1")), ("9:7f3c", Some("eDP-1:2"))]
        );
        let player = windows.iter().find(|w| w.id == "9:7f3c").unwrap();
        assert_eq!(
            (player.fullscreen, player.floating, player.minimized, player.focused),
            (Some(true), Some(true), Some(true), true)
        );
        assert_eq!(focused_window(&windows).map(|w| w.title), Some("Player".to_string()));
        assert_eq!((windows[2].pid, player.pid, player.column), (Some(812), None, None));
    }

    /// Stands in for mango: one connection per reply, which is dropped unanswered when `None`.
    /// Returns the listener so a test can see whether another request arrived.
    fn serve(listener: UnixListener, replies: Vec<Option<Vec<u8>>>) -> std::thread::JoinHandle<UnixListener> {
        std::thread::spawn(move || {
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut command = String::new();
                BufReader::new(stream.try_clone().unwrap()).read_line(&mut command).unwrap();
                assert_eq!(command, "get all-clients\n");
                if let Some(reply) = reply {
                    stream.write_all(&reply).unwrap();
                    stream.write_all(b"\n").unwrap();
                }
            }
            listener
        })
    }

    struct Run {
        end: End,
        state: shared::state::workspaces::WorkspacesState,
        windows: shared::state::windows::WindowsState,
        keyboard: shared::state::keyboard::KeyboardState,
        extra_request: bool,
    }

    /// Runs `follow` over `lines` against a fake mango answering `replies`. `listening` keeps the
    /// state receivers alive: dropped, `follow` stops at the first publish and leaves the state to
    /// inspect; kept, it runs to the end of `lines` and reports the loss.
    fn run(lines: &[u8], buffer: usize, replies: Vec<Option<Vec<u8>>>, listening: bool) -> Run {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mango.sock");
        let server = serve(UnixListener::bind(&path).unwrap(), replies);
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let (win_tx, win_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
        let windows = std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
        let mut publisher = StatePublisher::new(state.clone(), ws_tx, crate::compositor::CompositorKind::Mango);
        let mut windows_publisher = WindowsPublisher::new(windows.clone(), win_tx, "mango");
        let keyboard = LayoutSink::new(Path::new(FIXTURE));
        let _receivers = listening.then_some((ws_rx, win_rx));

        let end =
            follow(BufReader::with_capacity(buffer, lines), &path, &mut publisher, &mut windows_publisher, &keyboard);
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (state, windows) = (state.lock().unwrap().clone(), windows.lock().unwrap().clone());
        let keyboard = keyboard.state.lock().unwrap().clone();
        Run { end, state, windows, keyboard, extra_request: listener.accept().is_ok() }
    }

    fn monitors_with_layout(layout: &str) -> String {
        MONITORS.replace('\n', "").replace("Arabic (Egypt)", layout)
    }

    fn clients_line() -> Vec<u8> {
        CLIENTS.replace('\n', "").into_bytes()
    }

    #[test]
    fn junk_lines_are_skipped_without_a_clients_request_and_a_lost_stream_clears_everything() {
        let lines = format!("{0}\n{{\"error\":\"unknown command\"}}\n{0}\n", monitors_with_layout("Arabic (Egypt)"));
        // A one-byte buffer makes every line its own burst.
        let ran = run(lines.as_bytes(), 1, vec![Some(clients_line()), Some(clients_line())], true);

        assert_eq!(ran.end, End::Lost);
        assert!(!ran.extra_request);
        assert!(ran.state.outputs.is_empty() && ran.windows.windows.is_empty());
        assert_eq!(ran.keyboard, Default::default());
    }

    #[test]
    fn a_burst_of_snapshots_costs_one_clients_request_and_publishes_the_last() {
        let lines = ["First", "Second", "English (US)"].map(|name| monitors_with_layout(name) + "\n").concat();
        let ran = run(lines.as_bytes(), 1 << 16, vec![Some(clients_line())], false);

        assert_eq!(ran.end, End::Unwanted);
        assert!(!ran.extra_request);
        assert_eq!(
            ran.keyboard,
            shared::state::keyboard::KeyboardState {
                active_layout: "English (US)".to_string(),
                active_layout_code: Some("us".to_string()),
                active_layout_short: Some("en".to_string()),
                ..Default::default()
            },
            "mango names only the active layout, so `layouts` is absent"
        );
        assert_eq!(ran.state.outputs.len(), 2);
    }

    #[test]
    fn a_mango_line_over_the_limit_is_an_error_and_bad_utf8_is_replaced() {
        let read = |bytes: &[u8]| mango_read_line(&mut std::io::BufReader::new(bytes), 8);
        assert_eq!(read(b"0123456\n").unwrap().as_deref(), Some("0123456\n"));
        assert_eq!(read(b"01234567\n").unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(read(b"a\xffb").unwrap().as_deref(), Some("a\u{fffd}b"));
        assert_eq!(read(b"").unwrap(), None);
    }

    #[test]
    #[ignore = "run by every_mango_write_sends_its_dispatch_and_logs_mangos_verdict"]
    fn mango_writes_child() {
        crate::compositor::test_support::writes_child(|| {
            Mango.focus_workspace("eDP-1:2");
            Mango.focus_workspace("eDP-1:0");
            Mango.focus_window("7:7f3a");
            Mango.close_window("7");
            Mango.set_fullscreen("7", true, Some(true));
            Mango.set_fullscreen("7", true, Some(false));
            // 7 tiles, 9 floats, 5 is no client; 11 floats fullscreen and 12 maximized.
            Mango.set_floating("7", true);
            Mango.set_floating("7", false);
            Mango.set_floating("9", true);
            Mango.set_floating("9", false);
            Mango.set_floating("5", true);
            Mango.set_floating("11:7f3d", false);
            Mango.set_floating("12", false);
            Mango.set_overview(true);
            Mango.set_overview(false);
            Mango.focus_window("0");
            Mango.move_window("7", "eDP-1:1");
            Mango.switch_layout(1);
        });
    }

    /// Every write is one `dispatch` line on its own connection, in call order; mango answers
    /// `{"success":true}` or `{"error":...}`.
    #[test]
    fn every_mango_write_sends_its_dispatch_and_logs_mangos_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mango.sock");
        // As mango's `toggle_floating` does: the first toggle of a fullscreen or maximized window ends
        // that and leaves it floating.
        let toggled = std::sync::Mutex::new(Vec::new());
        let (requests, _) = crate::compositor::test_support::run_writes(
            "compositor::mango::tests::mango_writes_child",
            &socket,
            &[("MANGO_INSTANCE_SIGNATURE", socket.as_os_str())],
            crate::compositor::test_support::read_line,
            move |request| {
                let mut toggled = toggled.lock().unwrap();
                if let Some(id) = request.strip_prefix(b"dispatch togglefloating client,") {
                    toggled.push(id.trim_ascii().to_vec());
                }
                if request.starts_with(b"dispatch killclient") {
                    b"{\"error\":\"no such client\"}\n".to_vec()
                } else if request.starts_with(b"get") {
                    let [fullscreen, maximized] = [b"11", b"12"].map(|id| !toggled.iter().any(|t| t == id));
                    let clients = serde_json::json!({ "clients": [
                        { "id": 7 },
                        { "id": 9, "is_floating": true },
                        { "id": 11, "is_floating": true, "is_fullscreen": fullscreen },
                        { "id": 12, "is_floating": true, "is_maximized": maximized },
                    ]});
                    format!("{clients}\n").into_bytes()
                } else {
                    b"{\"success\":true}\n".to_vec()
                }
            },
            &[
                "workspaces: mango `viewcrossmon,2,^eDP-1$` succeeded",
                r#"windows: mango refused `killclient client,7`: {"error":"no such client"}"#,
                r#""eDP-1:0" is not a mango workspace id"#,
                r#"focusid("0") is not a mango window id"#,
                r#"move_window("7", "eDP-1:1") is not supported"#,
                "switch_layout(1) is not supported",
            ],
        );

        assert_eq!(
            requests,
            [
                "dispatch viewcrossmon,2,^eDP-1$\n",
                "dispatch focusid client,7\n",
                "dispatch killclient client,7\n",
                "dispatch togglefullscreen client,7\n",
                "get all-clients\n",
                "dispatch togglefloating client,7\n",
                "get all-clients\n",
                "get all-clients\n",
                "get all-clients\n",
                "dispatch togglefloating client,9\n",
                "get all-clients\n",
                "get all-clients\n",
                "dispatch togglefloating client,11\n",
                "get all-clients\n",
                "dispatch togglefloating client,11\n",
                "get all-clients\n",
                "dispatch togglefloating client,12\n",
                "get all-clients\n",
                "dispatch togglefloating client,12\n",
                "dispatch enteroverview\n",
                "dispatch leaveoverview\n",
            ]
        );
    }
}
