//! Hyprland over its two instance-directory sockets (ADR-0118).
//! Live against 0.56.2; the fixtures below still carry the shapes it was written to.
//!
//! 0.56 replaced the command socket's plain-text language with Lua: `dispatch <what>` is now
//! sugar for `return hl.dispatch(<what>)`, so the pre-0.56 `dispatch workspace 2` reaches the
//! parser as `hl.dispatch(workspace 2)` and dies on the space. Reads are untouched -- `j/` is
//! still the legacy path -- so a stale write syntax leaves a strip that tracks the compositor
//! perfectly and cannot drive it. Writes here target 0.56 and no earlier.
//!
//! Hyprland has no state event stream. `.socket2.sock` sends `event>>payload` lines; `.socket.sock`
//! returns the `hyprctl -j` JSON. On a workspace/monitor/window event, re-read
//! `workspaces`/`monitors`/`clients`/`activewindow`, reduce, and publish, once per burst: every
//! line already buffered joins the one that woke the reader (a window opening sends four or
//! five). A title change alone patches the last read from `windowtitlev2` without a request.
//!
//! How Hyprland's model lands on `WorkspaceRow`:
//!
//! - `id` is Hyprland's workspace id in decimal, opaque to configs. A positive id is the workspace's
//!   number, also `number`, and goes into [`focus_command`] as the plain decimal `workspace_selector`
//!   writes, so focusing a new number creates it. Named workspaces have negative ids and no `number`; Hyprland reads a negative number as a
//!   relative move, so [`named_selector`] swaps in `"name:<name>"`. `name` is set only when it
//!   differs from the number.
//! - Per-output active is `activeWorkspace`; focused is the active workspace of the monitor with
//!   `focused: true`, matching niri's `is_active`/`is_focused` split.
//! - `populated` is `windows`; `app_id` is the `class` of the lowest `focusHistoryID` (`0` focused,
//!   higher older), giving ADR-0117's "focused, else first" a real order.
//! - Focused window is `activewindow`, `{}` while a layer surface has focus. Using
//!   `clients[].focusHistoryID == 0` would incorrectly name the last toplevel.
//! - Specials ([`is_special`]) leave the rows and become `special` (ADR-0119),
//!   shown on the monitor naming them in `specialWorkspace`; toggle with
//!   [`toggle_special_command`]. A shown special does not replace
//!   the focused monitor's regular workspace.
//! - `active_client.fullscreen` is active-window `fullscreen`: int since Hyprland 0.42 (`0` none, `1`
//!   maximized, `2` fullscreen), bool before; only the real value counts.
//!
//! `spawn_reader` also folds every `clients` entry into a `windows` row, from the same reads.

use std::collections::HashSet;
use std::io::BufReader;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{Compositor, End, OutputsDone, Sinks, again, connect, keep_following, lost, toggle_needed};
use crate::capabilities::RETRY_FIRST;
use crate::capabilities::keyboard::controller::LayoutSink;
use crate::capabilities::outputs::{Change, Head, Outcome};
use shared::state::keyboard::KeyboardLayout;
use shared::{Capability, debug, warn, warn_first};

mod commands;
mod outputs;
mod wire;

use commands::*;
use wire::*;

pub(super) fn read<T: for<'de> Deserialize<'de>>(socket_path: &Path, name: &str) -> Option<T> {
    let reply = match hyprland_request(socket_path, &format!("j/{name}")) {
        Ok(reply) => reply,
        Err(err) => {
            debug!("Hyprland `{name}` request failed: {err}");
            return None;
        }
    };
    // A protocol change, not a dropped request: it fails every read, so it warns once.
    serde_json::from_str(&reply)
        .inspect_err(|err| {
            warn_first!(
                format!("hyprland-{name}"),
                "Hyprland `{name}` reply did not parse; its state stays stale: {err}"
            )
        })
        .ok()
}

fn read_state(socket_path: &Path) -> Option<State> {
    let workspaces: Vec<HyprlandWorkspace> = read(socket_path, "workspaces")?;
    let monitors: Vec<HyprlandMonitor> = read(socket_path, "monitors")?;
    let clients: Vec<HyprlandClient> = read(socket_path, "clients")?;
    let active = match hyprland_request(socket_path, "j/activewindow") {
        Ok(reply) => reply,
        Err(err) => {
            debug!("Hyprland `activewindow` request failed; skipping this update: {err}");
            return None;
        }
    };
    let active_client = parse_active_client(&active);
    Some((
        workspace_rows(&workspaces, &monitors, &clients),
        active_client.as_ref().map(to_focused_window),
        special_list(&workspaces, &monitors, &clients),
        window_rows(&clients, &monitors, active_client.as_ref().map(|client| client.address.as_str())),
    ))
}

/// [`read_state`], up to three tries: a slow reply would leave the state stale until the next event.
fn read_state_again(socket_path: &Path) -> Option<State> {
    (0..3).find_map(|_| read_state(socket_path))
}

/// `$HYPRLAND_INSTANCE_SIGNATURE`, or `None` when it is unset or empty.
///
/// [`super::detect_compositor`] probes with `var_os`, which accepts bytes `var` rejects, so a session
/// detected as Hyprland can still have no usable signature. An empty one builds
/// `$XDG_RUNTIME_DIR/hypr//.socket.sock`, which resolves and never connects.
fn hyprland_signature() -> Option<String> {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().filter(|signature| !signature.is_empty())
}

/// A socket in Hyprland's per-instance directory,
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. `"socket2.sock"` pushes
/// newline-terminated `event>>payload` lines; `"socket.sock"` answers one plain-text command per
/// connection (`j/workspaces` for JSON, `dispatch ...` for a write).
fn hyprland_socket_path(signature: &str, name: &str) -> PathBuf {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    hyprland_socket_path_in(&runtime_dir, signature, name)
}

/// The `join` half of [`hyprland_socket_path`], split from `$XDG_RUNTIME_DIR` lookup so tests avoid
/// `set_var`. `setenv` rewrites process-wide `environ` and races every concurrent `getenv` in the
/// test binary, even for unrelated variables.
fn hyprland_socket_path_in(runtime_dir: &str, signature: &str, name: &str) -> PathBuf {
    PathBuf::from(runtime_dir).join("hypr").join(signature).join(name)
}

/// One `.socket.sock` command. Hyprland answers once per connection and closes it: `j/<what>`
/// returns the `hyprctl -j` JSON, a write returns `ok` or the reason it refused (ADR-0118). Lossy:
/// Hyprland copies a client's title bytes into its JSON as they are.
pub(super) fn hyprland_request(socket_path: &Path, command: &str) -> std::io::Result<String> {
    let mut stream = connect(socket_path)?;
    stream.write_all(command.as_bytes())?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply)?;
    Ok(String::from_utf8_lossy_owned(reply))
}

/// A write and whether Hyprland took it, blocking; `capability` prefixes the log line. An unread reply
/// makes a refusal silent: a bad device, an index out of range.
fn hyprland_command(socket_path: &Path, command: &str, capability: &str) -> bool {
    match hyprland_request(socket_path, command) {
        Ok(reply) if reply.trim() == "ok" => {
            debug!(2; "{capability}: Hyprland command `{command}` succeeded");
            return true;
        }
        Ok(reply) => debug!("{capability}: Hyprland refused `{command}`: {}", reply.trim()),
        Err(err) => debug!("{capability}: Hyprland `{command}` request failed: {err}"),
    }
    false
}

impl LayoutSink {
    /// One `j/devices` read, on Hyprland's `activelayout` event and once at reader start.
    fn read_hyprland(&self, socket_path: &Path) {
        let reply = match again(|| hyprland_request(socket_path, "j/devices")) {
            Ok(reply) => reply,
            Err(err) => return debug!("Hyprland `devices` request failed; layout not updated this round: {err}"),
        };
        let Some(keyboard) = parse_hyprland_devices(&reply) else {
            return debug!("Hyprland `devices` reply held no usable keyboard entry; layout not updated this round");
        };
        self.apply_hyprland(keyboard);
    }

    fn apply_hyprland(&self, keyboard: HyprlandKeyboard) {
        // `variant` lines up with `layout` and may be shorter: `"us,eg"` comes with `""`.
        let variants = keyboard.variant.split(',').chain(std::iter::repeat(""));
        // xkbcommon trims each entry, so `"us, eg"` is a working config.
        let configured =
            keyboard.layout.split(',').zip(variants).map(|(layout, variant)| (layout.trim(), variant.trim()));
        let configured = configured.filter(|(layout, _)| !layout.is_empty());
        let mut layouts: Vec<_> = configured.map(|(layout, variant)| self.registry.coded(layout, variant)).collect();
        let index = keyboard.active_layout_index;
        let name = keyboard.active_keymap;
        // A `kb_file` or a virtual keyboard's own keymap leaves `layout` as configured, so a code
        // whose known name is not the active one describes some other layout.
        let active = match layouts.get(index as usize) {
            Some(entry) if entry.name.is_empty() || entry.name == name => KeyboardLayout { name, ..entry.clone() },
            _ => self.registry.named(&name),
        };
        if let Some(entry) = layouts.get_mut(index as usize) {
            entry.clone_from(&active);
        }
        self.write(active, index, Some(layouts));
    }
}

/// Needed fields from `j/devices`'s `keyboards` entries; comma-separated `layout` and `variant` are
/// the configured codes. `main` is Hyprland's `m_active`, reassigned on every key event, so it is
/// the keyboard being typed on, media and power-button nodes included. That is Hyprland's own answer
/// and is not narrowed here.
#[derive(Debug, Clone, Deserialize)]
struct HyprlandKeyboard {
    active_keymap: String,
    layout: String,
    #[serde(default)]
    variant: String,
    #[serde(default, deserialize_with = "layout_index")]
    active_layout_index: u32,
    #[serde(default)]
    main: bool,
}

/// `0` for an absent, null or out-of-range `active_layout_index`. `#[serde(default)]` covers only
/// an absent key, and `parse_hyprland_devices` drops an entry that fails to deserialize, so one bad
/// value costs the whole layout rather than one field. Same tolerance as `fullscreen_mode`.
fn layout_index<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_u64().and_then(|index| u32::try_from(index).ok()).unwrap_or(0))
}

fn parse_hyprland_devices(json: &str) -> Option<HyprlandKeyboard> {
    let root: serde_json::Value =
        serde_json::from_str(json).inspect_err(|err| debug!("Hyprland `devices` reply did not parse: {err}")).ok()?;
    let keyboards = root.get("keyboards")?.as_array()?;
    // `"none"`/`"error"` is what Hyprland reports for a device xkb resolved no layout for, which a
    // `wtype` virtual keyboard is while it holds `main`. Either draws as the layout name.
    let parsed: Vec<HyprlandKeyboard> = keyboards
        .iter()
        .filter_map(|keyboard| HyprlandKeyboard::deserialize(keyboard).ok())
        .filter(|k| !matches!(k.active_keymap.as_str(), "none" | "error"))
        .collect();
    parsed.iter().find(|k| k.main).cloned().or_else(|| parsed.into_iter().next())
}

/// Folds `.socket2.sock` bursts into the published state, re-reading over `command_path`.
fn follow<R: Read>(mut reader: BufReader<R>, command_path: &Path, sinks: &mut Sinks) -> End {
    sinks.keyboard.read_hyprland(command_path);
    let mut last = read_state_again(command_path);
    let mut urgent = HashSet::new();
    let mut changed = true;
    loop {
        if changed && let Some((rows, focused, special, windows)) = &last {
            let workspaces_alive = sinks.workspaces.publish(rows, focused.as_ref(), Some(special.as_slice()), None);
            let windows_alive = sinks.windows.publish(windows.clone());
            if !workspaces_alive && !windows_alive {
                return End::Unwanted;
            }
        }
        let burst = match read_burst(&mut reader) {
            Ok(Some(burst)) => burst,
            Ok(None) => break warn!("Hyprland event socket closed"),
            Err(err) => break warn!("Hyprland event socket read failed: {err}"),
        };
        if burst.layout {
            sinks.keyboard.read_hyprland(command_path);
        }
        if burst.reload {
            sinks.reloads.ring();
        }
        urgent.extend(burst.urgent);
        changed = false;
        // Urgency only changes on a read: an `urgent` event, focus and close all trigger one.
        if burst.reread {
            let Some(mut state) = read_state_again(command_path) else { continue };
            mark_urgent(&mut state, &mut urgent);
            last = Some(state);
            changed = true;
        } else if let Some(state) = &mut last {
            changed = !burst.titles.is_empty();
            burst.titles.iter().for_each(|(address, title)| patch_title(state, address, title));
        }
    }
    lost(sinks, None)
}

/// Hyprland over its two instance-directory sockets.
pub struct Hyprland;

impl Compositor for Hyprland {
    /// Connects to the event socket before the first state read, so an intervening change remains a
    /// line to process. One OS thread then re-reads once per burst with a trigger, reconnecting until
    /// no listener. Also drives `mantle.windows` from the same reads, and `keyboard`'s layout.
    fn spawn_reader(&self, mut sinks: Sinks) {
        let Some(signature) = hyprland_signature() else {
            return debug!(
                "HYPRLAND_INSTANCE_SIGNATURE is unset or empty; workspace and window reporting disabled for this run"
            );
        };
        let events_path = hyprland_socket_path(&signature, ".socket2.sock");
        let command_path = hyprland_socket_path(&signature, ".socket.sock");
        std::thread::spawn(move || {
            keep_following(
                "Hyprland",
                RETRY_FIRST,
                || UnixStream::connect(&events_path).map(BufReader::new),
                |reader| follow(reader, &command_path, &mut sinks),
            );
        });
    }

    fn announces_reload(&self) -> bool {
        true
    }

    fn read_outputs(&self) -> Option<std::io::Result<Vec<Head>>> {
        let heads = outputs::read_heads(&hyprland_socket_path(&hyprland_signature()?, ".socket.sock"));
        Some(heads.ok_or_else(|| std::io::Error::other("Hyprland did not list its monitors")))
    }

    fn power_outputs(&self, on: bool) -> bool {
        dispatch(format!(r#"hl.dsp.dpms({{ action = "{}" }})"#, if on { "on" } else { "off" }), "outputs");
        true
    }

    fn apply_outputs(&self, _: &[Head], changes: &[(String, Change)], done: OutputsDone) -> bool {
        let changes = changes.to_vec();
        on_command_socket(move |socket_path| {
            done(if outputs::apply(socket_path, &changes) { Outcome::Handled } else { Outcome::Refused });
        });
        true
    }

    /// `workspaces:focus(id)`; a new number creates the empty slot a strip can pad into.
    fn focus_workspace(&self, id: &str) {
        dispatch_to_workspace(id, Capability::Workspaces.as_str(), focus_command);
    }

    fn focus_window(&self, id: &str) {
        window_dispatch("hl.dsp.focus", id, None);
    }

    fn close_window(&self, id: &str) {
        window_dispatch("hl.dsp.window.close", id, None);
    }

    /// Hyprland only toggles, so a write is sent only on a real change.
    fn set_fullscreen(&self, id: &str, fullscreen: bool, current: Option<bool>) {
        if toggle_needed(current, fullscreen) {
            window_dispatch("hl.dsp.window.fullscreen", id, None);
        }
    }

    /// Same dispatcher as fullscreen, with `mode = "maximized"`.
    fn set_maximized(&self, id: &str, maximized: bool, current: Option<bool>) {
        if toggle_needed(current, maximized) {
            window_dispatch("hl.dsp.window.fullscreen", id, Some(("mode", "maximized")));
        }
    }

    /// An explicit action, so unlike fullscreen it needs no read of the current state.
    fn set_floating(&self, id: &str, floating: bool) {
        let action = if floating { "enable" } else { "disable" };
        window_dispatch("hl.dsp.window.float", id, Some(("action", action)));
    }

    fn move_window(&self, id: &str, workspace_id: &str) {
        let id = id.to_string();
        dispatch_to_workspace(workspace_id, Capability::Windows.as_str(), move |selector| {
            move_window_to_workspace_command(&id, selector)
        });
    }

    /// `workspaces:toggle_special(name)`.
    fn toggle_special(&self, name: &str) {
        dispatch(toggle_special_command(name), Capability::Workspaces.as_str());
    }

    /// `switchxkblayout main <index>` over `.socket.sock`. `main` is also Hyprland's device target
    /// for that keyboard, so no device name is tracked here.
    fn switch_layout(&self, index: usize) {
        on_command_socket(move |path| {
            hyprland_command(path, &format!("switchxkblayout main {index}"), "keyboard");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::keyboard::xkb::tests::{FIXTURE, layout};
    use crate::capabilities::windows::controller::StatePublisher as WindowsPublisher;
    use crate::capabilities::workspaces::controller::StatePublisher;

    #[test]
    fn a_failed_read_is_tried_again() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            drop(listener.accept());
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut asked = [0; 64];
                let read = stream.read(&mut asked).unwrap();
                let reply: &[u8] = if asked[..read].ends_with(b"activewindow") { b"{}" } else { b"[]" };
                stream.write_all(reply).unwrap();
            }
        });
        assert!(read_state_again(&path).is_some());
    }

    #[test]
    fn parse_hyprland_devices_reads_the_main_keyboard_and_gives_up_on_nothing_usable() {
        // `main` moves to whichever keyboard was typed on last, so array order names the wrong one.
        let two = r#"{"keyboards":[
            {"active_keymap":"English (US)","layout":"us,ara","active_layout_index":0,"main":false},
            {"active_keymap":"Arabic (Egypt)","layout":"us,ara","active_layout_index":1,"main":true}
        ]}"#;
        let one = r#"{"mice":[],"keyboards":[{"active_keymap":"Arabic (Egypt)","layout":"us,ara","active_layout_index":1}],"tablets":[]}"#;
        let omitted = r#"{"keyboards":[{"active_keymap":"English (US)","layout":"us"}]}"#;
        for (case, json, want) in [
            ("first entry", one, Some(("Arabic (Egypt)", 1))),
            ("main over array order", two, Some(("Arabic (Egypt)", 1))),
            ("index omitted defaults to 0", omitted, Some(("English (US)", 0))),
            ("empty keyboards", r#"{"keyboards":[]}"#, None),
            ("malformed json", "not json", None),
        ] {
            let got = parse_hyprland_devices(json);
            let got = got.as_ref().map(|k| (k.active_keymap.as_str(), k.active_layout_index));
            assert_eq!(got, want, "{case}");
        }
    }

    /// The state one `devices` reply leaves, with xkeyboard-config's registry read from `rules`.
    fn applied(rules: &str, keyboard: &str) -> shared::state::keyboard::KeyboardState {
        let sink = LayoutSink::new(Path::new(rules));
        sink.apply_hyprland(parse_hyprland_devices(&format!(r#"{{"keyboards":[{keyboard}]}}"#)).expect("should parse"));
        sink.state.lock().unwrap().clone()
    }

    #[test]
    fn apply_hyprland_layout_lists_the_configured_layouts_and_keeps_the_reported_index() {
        // Regression: the index was pinned to `0`, so Lua could not cycle from the reported value.
        let state = applied(
            FIXTURE,
            r#"{"active_keymap":"Arabic (Egypt)","layout":"us, eg,us,us","variant":"intl,, mine","active_layout_index":1,"main":true}"#,
        );
        assert_eq!(
            (state.active_layout.as_str(), state.active_layout_index, state.layout_count),
            ("Arabic (Egypt)", 1, 4)
        );
        assert_eq!(
            (state.active_layout_code.as_deref(), state.active_layout_short.as_deref()),
            (Some("eg"), Some("ar"))
        );
        assert_eq!(
            state.layouts.unwrap(),
            [
                layout("English (US, intl.)", Some("us(intl)"), Some("en")),
                layout("Arabic (Egypt)", Some("eg"), Some("ar")),
                layout("", Some("us(mine)"), None),
                layout("English (US)", Some("us"), Some("en")),
            ]
        );
    }

    #[test]
    fn a_hyprland_keymap_other_than_the_configured_one_is_looked_up_by_name() {
        for (configured, name, code, short) in [
            ("us", "Arabic (Egypt)", Some("eg"), Some("ar")),
            ("us", "My own keymap", None, None),
            ("", "Arabic (Egypt)", Some("eg"), Some("ar")),
        ] {
            let json = format!(r#"{{"active_keymap":"{name}","layout":"{configured}","active_layout_index":0}}"#);
            let state = applied(FIXTURE, &json);
            let active =
                layout(&state.active_layout, state.active_layout_code.as_deref(), state.active_layout_short.as_deref());
            assert_eq!(active, layout(name, code, short));
            assert_eq!(state.layouts.unwrap().first(), (!configured.is_empty()).then_some(&active));
        }
    }

    #[test]
    fn hyprland_codes_and_the_active_name_stand_without_xkeyboard_config() {
        let state =
            applied("", r#"{"active_keymap":"English (US)","layout":"us,eg","variant":"","active_layout_index":0}"#);
        assert_eq!((state.active_layout_code.as_deref(), state.active_layout_short), (Some("us"), None));
        assert_eq!(state.layouts.unwrap(), [layout("English (US)", Some("us"), None), layout("", Some("eg"), None)]);
    }

    #[test]
    fn parse_hyprland_devices_skips_a_keyboard_whose_keymap_hyprland_left_unresolved() {
        // `wtype` registers a virtual keyboard that takes `main` for the keystrokes it injects.
        let json = r#"{"keyboards":[
            {"active_keymap":"Arabic (Egypt)","layout":"us,ara","active_layout_index":1,"main":false},
            {"active_keymap":"none","layout":"us,ara","active_layout_index":0,"main":true}
        ]}"#;
        assert_eq!(parse_hyprland_devices(json).expect("should parse").active_keymap, "Arabic (Egypt)");

        let json = r#"{"keyboards":[{"active_keymap":"error","layout":"us,ara","main":true}]}"#;
        assert!(parse_hyprland_devices(json).is_none(), "the last good layout stands instead");
    }

    /// Hyprland copies a client's title bytes into its JSON as they are, so one Latin-1 title must
    /// not fail the whole read.
    #[test]
    fn a_reply_that_is_not_utf8_reads_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".socket.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.read_exact(&mut [0; b"j/clients".len()]).unwrap();
            conn.write_all(b"[{\"title\":\"caf\xe9\"}]").unwrap();
        });

        let clients: Option<serde_json::Value> = read(&path, "clients");

        server.join().unwrap();
        assert_eq!(clients, Some(serde_json::json!([{ "title": "caf\u{FFFD}" }])));
    }

    /// A fake `.socket.sock` answering every request `follow` makes at start: one workspace on one
    /// monitor, no windows.
    fn serve_commands(path: &Path) -> std::thread::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        let workspace = r#"[{"id":1,"name":"1","monitor":"DP-1","windows":0}]"#;
        let monitor =
            r#"[{"name":"DP-1","activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"name":""},"focused":true}]"#;
        std::thread::spawn(move || {
            for _ in ["devices", "workspaces", "monitors", "clients", "activewindow"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0; 64];
                let read = conn.read(&mut buf).unwrap();
                let asked = &buf[..read];
                let reply = match asked {
                    b"j/workspaces" => workspace,
                    b"j/monitors" => monitor,
                    b"j/clients" => "[]",
                    b"j/activewindow" => "{}",
                    _ => r#"{"keyboards":[]}"#,
                };
                conn.write_all(reply.as_bytes()).unwrap();
            }
        })
    }

    /// Runs `follow` over an event socket that closes at once, against [`serve_commands`]; each
    /// flag keeps that publisher's receiver alive. The end, and the outputs left published.
    fn run(workspaces_listening: bool, windows_listening: bool) -> (End, usize) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".socket.sock");
        let server = serve_commands(&path);
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let (win_tx, win_rx) = tokio::sync::mpsc::unbounded_channel();
        let _receivers = (workspaces_listening.then_some(ws_rx), windows_listening.then_some(win_rx));
        let state = std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
        let workspaces = StatePublisher::new(state.clone(), ws_tx, crate::compositor::CompositorKind::Hyprland);
        let windows_publisher = WindowsPublisher::new(Default::default(), win_tx, "hyprland");

        let keyboard = LayoutSink::new(Path::new(""));
        let mut sinks = Sinks { workspaces, windows: windows_publisher, keyboard, reloads: Default::default() };
        let end = follow(BufReader::new(&b""[..]), &path, &mut sinks);

        server.join().unwrap();
        let outputs = state.lock().unwrap().outputs.len();
        (end, outputs)
    }

    /// A closed event socket clears the state, so nothing stale shows while `keep_following`
    /// reconnects; one listener is enough to keep following, and with none `follow` stops at the
    /// first publish.
    #[test]
    fn a_closed_event_socket_clears_the_state_and_reports_a_loss() {
        assert_eq!(run(true, true), (End::Lost, 0), "a lost socket left the stale state up");
        assert_eq!(run(true, false), (End::Lost, 0));
        assert_eq!(run(false, true), (End::Lost, 0));
        assert_eq!(run(false, false), (End::Unwanted, 1), "the first read published the monitor");
    }

    #[test]
    #[ignore = "run by every_hyprland_write_sends_its_command_and_logs_hyprlands_verdict"]
    fn hyprland_writes_child() {
        crate::compositor::test_support::writes_child(|| {
            Hyprland.focus_workspace("3");
            Hyprland.focus_workspace("-98");
            Hyprland.focus_workspace("-5");
            Hyprland.focus_workspace("bad");
            Hyprland.focus_window("0xa");
            Hyprland.close_window("0xa");
            Hyprland.set_fullscreen("0xa", true, Some(true));
            Hyprland.set_fullscreen("0xa", true, None);
            Hyprland.set_fullscreen("0xa", false, Some(true));
            Hyprland.set_maximized("0xa", false, Some(false));
            Hyprland.set_maximized("0xa", true, Some(false));
            Hyprland.set_floating("0xa", true);
            Hyprland.set_floating("0xa", false);
            Hyprland.move_window("0xa", "2");
            Hyprland.move_window("0xa", "-98");
            Hyprland.toggle_special("special:term");
            Hyprland.switch_layout(1);
        });
    }

    /// Every write is one `.socket.sock` connection under `$XDG_RUNTIME_DIR/hypr/<signature>/`,
    /// in call order; a named workspace costs a `j/workspaces` read first. Hyprland answers `ok`
    /// or why it refused.
    #[test]
    fn every_hyprland_write_sends_its_command_and_logs_hyprlands_verdict() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("hypr/sig")).unwrap();
        let socket = dir.path().join("hypr/sig/.socket.sock");
        let (requests, _) = crate::compositor::test_support::run_writes(
            "compositor::hyprland::tests::hyprland_writes_child",
            &socket,
            &[("HYPRLAND_INSTANCE_SIGNATURE", "sig".as_ref()), ("XDG_RUNTIME_DIR", dir.path().as_os_str())],
            |stream| {
                // Hyprland's client never shuts its write half, so the request is one read.
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).unwrap();
                request.truncate(read);
                request
            },
            |request| match request {
                b"j/workspaces" => br#"[{"id":-98,"name":"chat"},{"id":2,"name":"2"}]"#.to_vec(),
                _ if request.starts_with(b"dispatch hl.dsp.window.close") => b"Invalid window".to_vec(),
                _ => b"ok".to_vec(),
            },
            &[
                "workspaces: Hyprland command `dispatch hl.dsp.focus({ workspace = 3 })` succeeded",
                r#"windows: Hyprland refused `dispatch hl.dsp.window.close({ window = "address:0xa" })`: Invalid window"#,
                "keyboard: Hyprland command `switchxkblayout main 1` succeeded",
                "no Hyprland workspace has id -5",
                r#""bad" is not a Hyprland workspace id"#,
            ],
        );

        assert_eq!(
            requests,
            [
                "dispatch hl.dsp.focus({ workspace = 3 })",
                "j/workspaces",
                r#"dispatch hl.dsp.focus({ workspace = "name:chat" })"#,
                "j/workspaces",
                r#"dispatch hl.dsp.focus({ window = "address:0xa" })"#,
                r#"dispatch hl.dsp.window.close({ window = "address:0xa" })"#,
                r#"dispatch hl.dsp.window.fullscreen({ window = "address:0xa" })"#,
                r#"dispatch hl.dsp.window.fullscreen({ window = "address:0xa" })"#,
                r#"dispatch hl.dsp.window.fullscreen({ window = "address:0xa", mode = "maximized" })"#,
                r#"dispatch hl.dsp.window.float({ window = "address:0xa", action = "enable" })"#,
                r#"dispatch hl.dsp.window.float({ window = "address:0xa", action = "disable" })"#,
                r#"dispatch hl.dsp.window.move({ window = "address:0xa", workspace = 2, follow = false })"#,
                "j/workspaces",
                r#"dispatch hl.dsp.window.move({ window = "address:0xa", workspace = "name:chat", follow = false })"#,
                r#"dispatch hl.dsp.workspace.toggle_special("term")"#,
                "switchxkblayout main 1",
            ]
        );
    }
}
