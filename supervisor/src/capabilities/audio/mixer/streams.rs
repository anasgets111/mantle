//! PipeWire stream nodes for `mantle.audio` and `mantle.privacy`: classifying a node by
//! `media.class`, and tracking audio streams, cameras, and microphone and screen captures from
//! their `info` events.

pub use shared::state::audio::AppStream;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use pipewire::keys;
use serde::Serialize;

use super::PropsLookup;
use super::clients::ClientProcess;
use super::state::MixerState;

/// `media.class` for playback streams, verified in `pw-dump`.
const STREAM_OUTPUT_AUDIO: &str = "Stream/Output/Audio";

/// `media.class` for camera and portal screencast sources (ADR-0034).
const VIDEO_SOURCE: &str = "Video/Source";

/// `media.class` for a video reader: a camera consumer when linked to a camera source (ADR-0034).
const STREAM_INPUT_VIDEO: &str = "Stream/Input/Video";

/// `media.class` for app audio capture (ADR-0137), distinct from `source_volume`, a device
/// setting that says nothing about whether anything is listening.
const STREAM_INPUT_AUDIO: &str = "Stream/Input/Audio";

/// `media.class` for screen-capture producers (ADR-0137). Most compositors and portals advertise
/// `Stream/Output/Video`; portals advertising `Video/Source` (e.g. `xdg-desktop-portal-hyprland`)
/// are classified through [`is_screencast_source`].
///
/// ponytail: `wf-recorder`, `grim`, and other wlr-screencopy clients never reach PipeWire. Catching
/// them needs compositor-reported screencopy clients, which niri-ipc does not provide.
const STREAM_OUTPUT_VIDEO: &str = "Stream/Output/Video";

/// A capture reading a sink monitor, as cava and every visualiser does; the property beats a name list.
fn is_monitor_capture(props: &impl PropsLookup) -> bool {
    props.get_prop(*keys::STREAM_CAPTURE_SINK) == Some("true")
}

/// Screen-capture producers from portals that advertise `Video/Source` (e.g. `xdg-desktop-portal-hyprland`)
/// rather than `Stream/Output/Video`. A physical webcam is a hardware device (`device.api = "v4l2"`
/// or `media.role = "Camera"`).
fn is_screencast_source(props: &impl PropsLookup) -> bool {
    if props.get_prop(*keys::MEDIA_ROLE) == Some("Camera")
        || props.get_prop(*keys::DEVICE_API).is_some()
        || props.get_prop("api.v4l2.path").is_some()
    {
        return false;
    }
    let matches_screencast = |val: &str| {
        val.starts_with("xdph-")
            || val.starts_with("xdpw-")
            || val.contains("portal")
            || val.contains("screencast")
            || val.contains("screencopy")
    };
    props.get_prop(*keys::NODE_NAME).is_some_and(matches_screencast)
        || props.get_prop(*keys::MEDIA_NAME).is_some_and(matches_screencast)
        || props.get_prop(*keys::APP_NAME).is_some_and(matches_screencast)
        || props.get_prop(*keys::APP_PROCESS_BINARY).is_some_and(matches_screencast)
}

/// Node kind chosen at `global` time and carried into `info`; state-only `info` props can be empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeKind {
    Audio,
    Video,
    CameraStream,
    Microphone,
    Screencast,
}

/// Classifies a `global` event by `media.class`; `None` covers sinks, sources, and other nodes.
pub(super) fn classify(props: &impl PropsLookup) -> Option<NodeKind> {
    match props.get_prop(*keys::MEDIA_CLASS) {
        Some(STREAM_OUTPUT_AUDIO) => Some(NodeKind::Audio),
        Some(VIDEO_SOURCE) => Some(if is_screencast_source(props) { NodeKind::Screencast } else { NodeKind::Video }),
        Some(STREAM_INPUT_AUDIO) => Some(NodeKind::Microphone),
        Some(STREAM_INPUT_VIDEO) => Some(NodeKind::CameraStream),
        Some(STREAM_OUTPUT_VIDEO) => Some(NodeKind::Screencast),
        _ => None,
    }
}

/// Parses an audio stream whose process is known and resolves the process name. The node's own
/// `application.process.id` and binary win, then what it was listed with, then its Client's.
/// `None` also covers a node PipeWire has not finished populating, a monitor capture, a peak
/// meter (`stream.monitor`), and a notification sound, which pipewire-pulse maps the `event` role to.
fn parse_stream_props(
    proc_root: &Path,
    node_id: u32,
    props: &impl PropsLookup,
    known: Option<&AppStream>,
    clients: &HashMap<u32, ClientProcess>,
) -> Option<AppStream> {
    let recording = match classify(props)? {
        NodeKind::Audio => false,
        NodeKind::Microphone => true,
        _ => return None,
    };
    if is_monitor_capture(props)
        || props.get_prop(*keys::STREAM_MONITOR) == Some("true")
        || props.get_prop(*keys::MEDIA_ROLE) == Some("Notification")
    {
        return None;
    }
    // A module's stream (loopback, filter chain) has a link group, and its Client is the module's host.
    let client = match props.get_prop("node.link-group") {
        None => prop_u32(props, *keys::CLIENT_ID).and_then(|id| clients.get(&id)),
        Some(_) => None,
    };
    let own_pid = props.get_prop(*keys::APP_PROCESS_ID).and_then(|pid| pid.parse().ok());
    let pid = own_pid.or(known.map(|app| app.pid)).or(client.map(|client| client.pid))?;
    let known = known.filter(|app| app.pid == pid);
    let client = client.filter(|client| client.pid == pid);
    let prop = |key: &str| props.get_prop(key).map(str::to_string);
    Some(AppStream {
        id: node_id,
        pid,
        name: prop(*keys::APP_NAME),
        media_name: prop(*keys::MEDIA_NAME),
        // The node's earlier name stands until it is removed; its `comm` is not reread on every PROPS event.
        process_name: known
            .and_then(|app| app.process_name.clone())
            .or_else(|| crate::capabilities::sysfs::read_comm(proc_root, pid.try_into().ok()?)),
        binary: prop(*keys::APP_PROCESS_BINARY)
            .or_else(|| known.and_then(|app| app.binary.clone()))
            .or_else(|| client.and_then(|client| client.binary.clone())),
        icon: prop(*keys::APP_ICON_NAME).or_else(|| prop(*keys::MEDIA_ICON_NAME)),
        recording,
        volume: None,
        muted: false,
        target: None,
        pinned_to: None,
    })
}

/// Parses `node_id`'s `props` into `apps`; whether `apps` changed.
pub(super) fn update_stream(
    proc_root: &Path,
    apps: &mut BTreeMap<u32, AppStream>,
    clients: &HashMap<u32, ClientProcess>,
    node_id: u32,
    props: &impl PropsLookup,
) -> bool {
    let parsed = parse_stream_props(proc_root, node_id, props, apps.get(&node_id), clients);
    upsert_or_remove(apps, node_id, parsed)
}

impl MixerState {
    /// Applies a bound node's `info`. Gated on `NodeChangeMask::PROPS`: state-only events carry
    /// empty props and must not drop a live stream. `global_bind`'s first `info` has PROPS.
    /// Returns whether `apps` changed, as does [`apply_capture_info_event`].
    pub(super) fn apply_stream_info(
        &mut self,
        proc_root: &Path,
        node_id: u32,
        has_props_change: bool,
        props: HashMap<String, String>,
    ) -> bool {
        if !has_props_change {
            return false;
        }
        let changed = update_stream(proc_root, &mut self.apps, &self.clients, node_id, &props);
        self.stream_props.insert(node_id, props);
        changed
    }
}

/// Stores `parsed` under `node_id`, or removes the entry when it is `None`; whether the map changed.
fn upsert_or_remove<V: PartialEq>(map: &mut BTreeMap<u32, V>, node_id: u32, parsed: Option<V>) -> bool {
    match parsed {
        Some(value) if map.get(&node_id) == Some(&value) => false,
        Some(value) => {
            map.insert(node_id, value);
            true
        }
        None => map.remove(&node_id).is_some(),
    }
}

pub(super) fn prop_u32(props: &impl PropsLookup, key: &str) -> Option<u32> {
    props.get_prop(key)?.parse().ok()
}

/// One microphone or screen-capture stream (ADR-0137); the list it is in supplies the kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaptureApp {
    /// PipeWire registry id, its list's key.
    pub node_id: u32,
    /// The node's `application.process.id`, which native and portal-created streams omit. A naming
    /// hint after `app_name`, never an identity.
    pub pid: Option<u32>,
    /// `application.name`, if the client set one.
    pub app_name: Option<String>,
    /// Whether PipeWire reports `Running`. `Idle`/`Suspended` means the app holds the device open
    /// without reading, as a browser tab does between calls, and is not capture.
    pub running: bool,
}

/// Parses `props` for `kind`. `pid` is optional: these lists have only PipeWire, so dropping a
/// pid-less node would drop the capture.
fn parse_capture_props(node_id: u32, kind: NodeKind, props: &impl PropsLookup) -> Option<CaptureApp> {
    if classify(props) != Some(kind) {
        return None;
    }
    if kind == NodeKind::Microphone && is_monitor_capture(props) {
        return None;
    }
    Some(CaptureApp {
        node_id,
        pid: prop_u32(props, *keys::APP_PROCESS_ID),
        app_name: props.get_prop(*keys::APP_NAME).or_else(|| props.get_prop(*keys::NODE_NAME)).map(str::to_string),
        // Set by the caller from this `info` event.
        running: false,
    })
}

/// Applies one capture `info`. Props are gated on PROPS because other events carry a non-null
/// empty dict; `pw_node_info::state` is complete on every event, so `running` is not gated. The
/// STATE bit only says whether it moved since the last one.
pub(super) fn apply_capture_info_event(
    apps: &mut BTreeMap<u32, CaptureApp>,
    node_id: u32,
    kind: NodeKind,
    has_props_change: bool,
    props: Option<&impl PropsLookup>,
    running: bool,
) -> bool {
    if has_props_change {
        let parsed = props.and_then(|props| parse_capture_props(node_id, kind, props));
        return upsert_or_remove(apps, node_id, parsed.map(|app| CaptureApp { running, ..app }));
    }
    // An unknown node stays unknown: a state event must not resurrect a rejected monitor capture.
    match apps.get_mut(&node_id) {
        Some(app) if app.running != running => {
            app.running = running;
            true
        }
        _ => false,
    }
}

/// Running entries only. Idle streams stay tracked so a later `Running` needs no re-parse.
pub(super) fn running(apps: &BTreeMap<u32, CaptureApp>) -> Vec<CaptureApp> {
    apps.values().filter(|app| app.running).cloned().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn capture_props(media_class: &str) -> HashMap<String, String> {
        HashMap::from([
            ("media.class".to_string(), media_class.to_string()),
            ("application.name".to_string(), "Firefox".to_string()),
            ("application.process.id".to_string(), "42".to_string()),
        ])
    }

    #[test]
    fn classify_tells_the_node_kinds_apart_by_media_class() {
        for (media_class, expected) in [
            ("Stream/Output/Audio", NodeKind::Audio),
            ("Video/Source", NodeKind::Video),
            ("Stream/Input/Audio", NodeKind::Microphone),
            ("Stream/Output/Video", NodeKind::Screencast),
            ("Stream/Input/Video", NodeKind::CameraStream),
        ] {
            let props = HashMap::from([("media.class".to_string(), media_class.to_string())]);
            assert_eq!(classify(&props), Some(expected), "{media_class}");
        }
        let props = HashMap::from([("media.class".to_string(), "Audio/Sink".to_string())]);
        assert_eq!(classify(&props), None, "a sink is bound by the device path, not this one");
    }

    #[test]
    fn a_portal_screencast_node_is_classified_and_tracked_with_or_without_client_props() {
        let props = |extra: &[(&str, &str)]| -> HashMap<String, String> {
            let base = [("media.class", "Video/Source")];
            base.iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let hyprland = "xdg-desktop-portal-hyprland";
        // (props, node id, expected pid)
        for (props, node_id, pid) in [
            (
                props(&[
                    ("node.name", "xdph-streaming-1234"),
                    ("application.name", hyprland),
                    ("application.process.binary", hyprland),
                    ("application.process.id", "42"),
                ]),
                1,
                Some(42),
            ),
            (props(&[("media.name", "xdph-streaming-628754"), ("node.name", hyprland)]), 104, None),
        ] {
            assert_eq!(classify(&props), Some(NodeKind::Screencast));
            let mut apps = BTreeMap::new();
            apply_capture_info_event(&mut apps, node_id, NodeKind::Screencast, true, Some(&props), true);
            let expected = CaptureApp { node_id, pid, app_name: Some(hyprland.to_string()), running: true };
            assert_eq!(running(&apps), vec![expected]);
        }
    }

    /// A browser tab holds capture open between calls; publishing idle would light privacy forever.
    #[test]
    fn an_idle_capture_stream_is_tracked_but_not_published() {
        let mut apps = BTreeMap::new();
        apply_capture_info_event(
            &mut apps,
            1,
            NodeKind::Microphone,
            true,
            Some(&capture_props("Stream/Input/Audio")),
            false,
        );
        assert!(running(&apps).is_empty(), "an idle stream is not capture");

        let empty: HashMap<String, String> = HashMap::new();
        assert!(apply_capture_info_event(&mut apps, 1, NodeKind::Microphone, false, Some(&empty), true));
        assert_eq!(running(&apps).len(), 1, "the same node going Running must publish without a re-parse");
    }

    #[test]
    fn a_state_event_cannot_resurrect_a_node_whose_props_were_rejected() {
        let mut props = capture_props("Stream/Input/Audio");
        props.insert("stream.capture.sink".to_string(), "true".to_string());

        let mut apps = BTreeMap::new();
        apply_capture_info_event(&mut apps, 1, NodeKind::Microphone, true, Some(&props), true);
        let empty: HashMap<String, String> = HashMap::new();
        apply_capture_info_event(&mut apps, 1, NodeKind::Microphone, false, Some(&empty), true);

        assert!(running(&apps).is_empty());
    }

    fn zen_browser_stream_props() -> HashMap<String, String> {
        HashMap::from([
            ("media.class".to_string(), "Stream/Output/Audio".to_string()),
            ("application.name".to_string(), "Zen".to_string()),
            ("application.process.id".to_string(), "1538319".to_string()),
            ("application.process.binary".to_string(), "zen-bin".to_string()),
            ("client.id".to_string(), "97".to_string()),
            ("node.name".to_string(), "Zen".to_string()),
        ])
    }

    #[test]
    fn parse_stream_props_builds_an_app_stream_from_a_real_node_a_capture_a_nameless_pid() {
        let proc = tempfile::tempdir().unwrap();
        let parsed = parse_stream_props(proc.path(), 1, &zen_browser_stream_props(), None, &HashMap::new())
            .expect("should parse as an audio stream");
        assert_eq!(parsed.pid, 1538319);
        assert_eq!(parsed.name, Some("Zen".to_string()));
        assert_eq!(parsed.binary, Some("zen-bin".to_string()));
        assert!(!parsed.recording);
        assert_eq!((parsed.volume, parsed.muted), (None, false), "volume lives on a param and joins in publish_audio");

        let parsed = parse_stream_props(proc.path(), 1, &capture_props("Stream/Input/Audio"), None, &HashMap::new())
            .expect("a call's mic parses");
        assert!(parsed.recording, "an input stream is recording");

        let props = HashMap::from([
            ("media.class".to_string(), "Stream/Output/Audio".to_string()),
            ("application.process.id".to_string(), "1234".to_string()),
        ]);
        let parsed =
            parse_stream_props(proc.path(), 1, &props, None, &HashMap::new()).expect("pid alone is enough to parse");
        assert_eq!(parsed.name, None, "a missing app name is allowed");
    }
}
