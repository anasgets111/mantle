//! `mantle.privacy` snapshot payload.

use serde::Serialize;

/// One app using a camera, microphone or screen capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PrivacyUser {
    /// PipeWire `application.name`, else `/proc/<pid>/comm`, else `"pid 1234"` (or `"node 56"`,
    /// `"cast 7"`); never empty.
    pub app_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PrivacyState {
    /// Apps using a camera, one per name: running PipeWire video streams linked to a camera, and
    /// processes holding a `/dev/videoN` open outside PipeWire. Empty when none is.
    pub camera_users: Vec<PrivacyUser>,
    /// Apps with a running PipeWire audio capture, one per name (ADR-0137). Idle streams and
    /// sink-monitor captures are absent; a muted microphone still counts.
    pub microphone_users: Vec<PrivacyUser>,
    /// Apps capturing the screen or a window, one per name (ADR-0137): running PipeWire screen-capture
    /// streams and, on niri, recorders that capture through the compositor, such as `wf-recorder`. Mantle's own window
    /// previews and single screenshots never appear.
    pub screencast_users: Vec<PrivacyUser>,
}
