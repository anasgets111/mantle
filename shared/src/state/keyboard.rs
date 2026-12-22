//! `mantle.keyboard` snapshot payload.

use serde::Serialize;

/// `mantle.keyboard`'s payload (ADR-0034). Lock keys read `false` when no source resolves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct KeyboardState {
    /// Keyboard backlight, `0` to `100`, or `nil` without a backlight device or readable level.
    /// Refreshes on hardware hotkeys and `set_backlight` only, not on other software writes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backlight_percent: Option<u8>,
    /// Caps Lock is on.
    pub caps_lock: bool,
    /// Num Lock is on.
    pub num_lock: bool,
    /// Scroll Lock is on.
    pub scroll_lock: bool,
    /// Layout display name, e.g. `"English (US)"`; empty before the compositor answers or without one.
    pub active_layout: String,
    /// The active layout's xkb code, e.g. `"us"`, or `"us(intl)"` with a variant. `nil` when its
    /// display name is not in xkeyboard-config or names two layouts; Hyprland reports the
    /// configured code itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_layout_code: Option<String>,
    /// The active layout's short name from xkeyboard-config, e.g. `"en"`; a variant without one has
    /// its layout's. `nil` when there is none or the layout can't be looked up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_layout_short: Option<String>,
    /// 0-based position of the active layout, as `switch_layout` takes it.
    pub active_layout_index: u32,
    /// Configured layout count; below `2` there is nothing to switch.
    pub layout_count: u32,
    /// Every configured layout, in `switch_layout` order. `nil` before the compositor answers,
    /// without one, and on mango, which reports only the active layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layouts: Option<Vec<KeyboardLayout>>,
}

/// One configured keyboard layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct KeyboardLayout {
    /// Display name, e.g. `"English (US)"`. Empty when the compositor has none for it and, on
    /// Hyprland, for an inactive layout xkeyboard-config does not list.
    pub name: String,
    /// Its code, as `active_layout_code`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Its short name, as `active_layout_short`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
}
