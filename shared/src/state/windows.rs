//! `mantle.windows` snapshot payload.

use serde::Serialize;

/// `mantle.windows` payload; `nil` with no niri, Hyprland, sway, mango or wlr-foreign-toplevel
/// backend.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WindowsState {
    /// `"niri"`, `"hyprland"`, `"sway"`, `"mango"`, or `"wlr_foreign_toplevel"`.
    pub source: String,
    /// Sorted by numeric `workspace_id`, then Hyprland named ones. Windows with a non-numeric id
    /// (sway names such as `1:web`, mango's `DP-1:3`) or none come last, in backend order.
    pub windows: Vec<WindowEntry>,
}

/// One toplevel window. `nil` optional fields are ones the backend does not report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WindowEntry {
    /// Opaque, backend-shaped id for the `windows` actions and `capture.window`: compare it, never parse
    /// it. One exception: on sway and mango `id:match("^%d+")` is the id `swaymsg` and `mmsg` take.
    pub id: String,
    /// Window title; empty when unset.
    pub title: String,
    /// Wayland `app_id` (Hyprland's `class`); empty when unset.
    pub app_id: String,
    /// `WorkspaceEntry.id`; `nil` on wlr and on Hyprland special workspaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Connector name; `nil` when unknown. On wlr, the earliest-entered output the window is still on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Whether the window has keyboard focus.
    pub focused: bool,
    /// Place in most-recently-focused order: `1` is the window with focus, or the last one that had it
    /// while a launcher or other panel holds the keyboard, and `2` the one before. Windows not focused
    /// since Mantle started follow, in the compositor's own order where it reports one (niri, Hyprland).
    pub focus_order: usize,
    /// Whether the window floats rather than tiles; `nil` on wlr.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub floating: Option<bool>,
    /// Whether the window is fullscreen; `nil` on niri.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fullscreen: Option<bool>,
    /// Whether the window is minimized; `nil` on niri, Hyprland and sway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimized: Option<bool>,
    /// Whether the window is maximized; `nil` on niri and sway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximized: Option<bool>,
    /// 1-based column in niri's scrolling layout; `nil` while the window floats or is dragged, and on
    /// other backends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    /// 1-based tile within `column`, counted from the top; `nil` when `column` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tile: Option<usize>,
    /// Process id of the window's client; `nil` when the compositor knows none, and on wlr. Windows
    /// of one process share it, and an Xwayland or portal window may name a helper process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Whether the window is asking for attention; always `false` on wlr, which has no such state.
    pub urgent: bool,
}

/// A window id on a backend whose own ids are not capture ids: `"<native>:<capture id>"`, where the
/// capture id is an ext-foreign-toplevel-list identifier. A window without one keeps the colon, so
/// neither half is ever taken for the other.
pub fn join_id(native: impl std::fmt::Display, capture: Option<&str>) -> String {
    format!("{native}:{}", capture.unwrap_or_default())
}

/// The half the compositor's commands take: all of an id without a colon.
pub fn native_id(id: &str) -> &str {
    id.split_once(':').map_or(id, |(native, _)| native)
}

/// The half a toplevel is captured by: all of an id without a colon, as on niri and Hyprland. `None`
/// when the backend gave the window none.
pub fn capture_id(id: &str) -> Option<&str> {
    let capture = id.split_once(':').map_or(id, |(_, capture)| capture);
    (!capture.is_empty()).then_some(capture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_splits_at_its_first_colon_and_a_missing_half_is_never_guessed() {
        assert_eq!((join_id(12, Some("a:b")), join_id("wlr8", None)), ("12:a:b".into(), "wlr8:".into()));
        for (id, native, capture) in [
            ("8", "8", Some("8")),
            ("0xa11ce", "0xa11ce", Some("0xa11ce")),
            ("12:a:b", "12", Some("a:b")),
            ("12:", "12", None),
            ("", "", None),
        ] {
            assert_eq!((native_id(id), capture_id(id)), (native, capture), "{id:?}");
        }
    }
}
