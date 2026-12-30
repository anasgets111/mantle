//! PipeWire `Client`s as the fallback for a stream's owning process: a native client names its
//! process on its Client alone, where a pipewire-pulse stream carries the app's on the node.

use std::path::Path;

use pipewire::keys;

use super::PropsLookup;
use super::state::MixerState;
use super::streams::{prop_u32, update_stream};

/// The process a Client's streams may be listed under.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ClientProcess {
    pub(super) pid: i32,
    pub(super) binary: Option<String>,
}

/// Reads a Client's process, or `None` when its streams must not borrow one: a pipewire-pulse
/// client, whose missing pid PipeWire fills with the server's, and a `pipewire` process (daemon,
/// pulse server or `pipewire -c`), whose streams belong to modules.
///
/// The claimed pid must match `pipewire.sec.pid`, the socket peer's pid from the kernel. A sandboxed
/// app claims its pid namespace's number, another process here, and a portal's socket is the portal's.
///
/// ponytail: sandboxed and portal streams stay out of `apps`; upgrade: accept `sec.pid` when the last `NSpid` in its
/// `/proc/<pid>/status` is the claimed pid, which lists a sandboxed app that connected by itself.
fn parse_client(props: &impl PropsLookup) -> Option<ClientProcess> {
    let binary = props.get_prop(*keys::APP_PROCESS_BINARY);
    if props.get_prop(*keys::CLIENT_API) == Some("pipewire-pulse") || binary == Some("pipewire") {
        return None;
    }
    let pid = props.get_prop(*keys::APP_PROCESS_ID)?.parse().ok()?;
    let peer: i32 = props.get_prop(*keys::SEC_PID)?.parse().ok()?;
    (pid == peer).then(|| ClientProcess { pid, binary: binary.map(str::to_string) })
}

impl MixerState {
    /// Records Client `id`'s process and parses its streams again: either can arrive first.
    pub(super) fn apply_client_info(&mut self, proc_root: &Path, id: u32, props: &impl PropsLookup) {
        match parse_client(props) {
            Some(process) => self.clients.insert(id, process),
            None => self.clients.remove(&id),
        };
        let mut changed = false;
        for (&node, props) in &self.stream_props {
            if prop_u32(props, *keys::CLIENT_ID) == Some(id) {
                changed |= update_stream(proc_root, &mut self.apps, &self.clients, node, props);
            }
        }
        if changed {
            self.publish_audio();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::state::PrivacySources;
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
    }

    /// `mpv --ao=pipewire`, from `pw-dump`.
    fn mpv_client() -> HashMap<String, String> {
        props(&[
            ("application.name", "mpv"),
            ("application.process.binary", "mpv"),
            ("application.process.id", "1452735"),
            ("pipewire.sec.pid", "1452735"),
        ])
    }

    fn mpv_node() -> HashMap<String, String> {
        props(&[
            ("application.icon-name", "mpv"),
            ("application.name", "mpv"),
            ("client.id", "38"),
            ("media.class", "Stream/Output/Audio"),
        ])
    }

    fn with(mut base: HashMap<String, String>, pairs: &[(&str, &str)]) -> HashMap<String, String> {
        base.extend(props(pairs));
        base
    }

    /// `/proc` with mpv's `comm`, and an unpublished state.
    fn fixture() -> (tempfile::TempDir, MixerState) {
        let proc = tempfile::tempdir().unwrap();
        std::fs::create_dir(proc.path().join("1452735")).unwrap();
        std::fs::write(proc.path().join("1452735/comm"), "mpv\n").unwrap();
        let (updates, _) = tokio::sync::mpsc::unbounded_channel();
        let (privacy, _) = tokio::sync::watch::channel(PrivacySources::default());
        (proc, MixerState::new(updates, privacy))
    }

    /// The pid, binary and `comm` node 39 is listed with.
    fn listed(state: &MixerState) -> Option<(i32, Option<&str>, Option<&str>)> {
        state.apps.get(&39).map(|app| (app.pid, app.binary.as_deref(), app.process_name.as_deref()))
    }

    const MPV: Option<(i32, Option<&str>, Option<&str>)> = Some((1452735, Some("mpv"), Some("mpv")));

    #[test]
    fn a_native_stream_takes_its_clients_process_in_either_order_and_keeps_it() {
        let (proc, mut state) = fixture();
        state.apply_client_info(proc.path(), 38, &mpv_client());
        assert!(state.apply_stream_info(proc.path(), 39, true, mpv_node()));
        assert_eq!(listed(&state), MPV);

        let (proc, mut state) = fixture();
        assert!(!state.apply_stream_info(proc.path(), 39, true, mpv_node()));
        state.apply_client_info(proc.path(), 38, &props(&[("pipewire.sec.pid", "1452735")]));
        state.apply_client_info(proc.path(), 77, &mpv_client());
        assert_eq!(listed(&state), None, "a Client without its properties yet, and another's");
        let (updates, mut published) = tokio::sync::mpsc::unbounded_channel();
        (state.hydrated, state.updates) = (true, updates);
        state.apply_client_info(proc.path(), 38, &mpv_client());
        assert_eq!(published.try_recv().expect("the late Client publishes its stream").apps.len(), 1);
        assert_eq!(listed(&state), MPV);

        assert!(!state.apply_stream_info(proc.path(), 39, false, HashMap::new()));
        assert_eq!(listed(&state), MPV, "a state-only event carries no properties and must not drop the stream");

        state.remove_global(38);
        state.apply_stream_info(proc.path(), 39, true, with(mpv_node(), &[("media.name", "next.flac")]));
        assert_eq!(listed(&state), MPV, "the row stays until its node goes");
        assert_eq!(state.apps[&39].media_name.as_deref(), Some("next.flac"));
        state.remove_global(39);
        state.apply_client_info(proc.path(), 38, &mpv_client());
        assert_eq!(listed(&state), None, "a removed stream does not come back");
    }

    #[test]
    fn a_client_whose_id_is_reused_does_not_own_the_old_ones_stream() {
        let (proc, mut state) = fixture();
        state.apply_stream_info(proc.path(), 39, true, mpv_node());
        state.apply_client_info(proc.path(), 38, &props(&[]));
        state.remove_global(38);
        state.apply_client_info(proc.path(), 38, &mpv_client());
        assert_eq!(listed(&state), None);

        state.remove_global(38);
        state.apply_stream_info(proc.path(), 39, true, mpv_node());
        assert_eq!(listed(&state), None, "a gone Client lends nothing to a stream that names its id");
    }

    #[test]
    fn the_nodes_own_values_win_and_a_binary_is_not_taken_from_another_process() {
        let (proc, mut state) = fixture();
        state.apply_client_info(proc.path(), 38, &mpv_client());
        for (own, expected) in [
            (&[("application.process.id", "42")][..], (42, None)),
            (&[("application.process.id", "1452735")], (1452735, Some("mpv"))),
            (&[("application.process.binary", "umpv")], (1452735, Some("umpv"))),
        ] {
            state.apps.clear();
            state.apply_stream_info(proc.path(), 39, true, with(mpv_node(), own));
            assert_eq!(listed(&state).map(|(pid, binary, _)| (pid, binary)), Some(expected));
        }
    }

    #[test]
    fn a_client_that_names_no_process_of_its_own_lends_none() {
        for (client, why) in [
            (with(mpv_client(), &[("client.api", "pipewire-pulse")]), "the pid is the pulse server's"),
            (with(mpv_client(), &[("application.process.binary", "pipewire")]), "a module's host"),
            (with(mpv_client(), &[("application.process.id", "2")]), "a pid from the app's own namespace"),
            (with(mpv_client(), &[("pipewire.sec.pid", "1455")]), "the portal's socket"),
            (props(&[("application.process.id", "1452735")]), "no kernel-checked pid"),
        ] {
            assert_eq!(parse_client(&client), None, "{why}");
        }
    }

    #[test]
    fn a_modules_stream_a_meter_a_monitor_capture_and_a_notification_stay_out() {
        let (proc, mut state) = fixture();
        state.apply_client_info(proc.path(), 38, &mpv_client());
        for extra in [
            ("node.link-group", "loopback-1557-17"),
            ("stream.monitor", "true"),
            ("stream.capture.sink", "true"),
            ("media.role", "Notification"),
        ] {
            assert!(!state.apply_stream_info(proc.path(), 39, true, with(mpv_node(), &[extra])), "{extra:?}");
        }
    }
}
