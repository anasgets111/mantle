//! `mantle.outputs` snapshot payload, and the settings `set` takes and the kept file holds.

use serde::{Deserialize, Serialize};

/// `mantle.outputs` payload; `nil` until the compositor lists its screens, and on one without
/// wlr-output-management.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OutputsState {
    /// Every connected screen, disabled ones included, sorted by `name`.
    pub outputs: Vec<OutputEntry>,
    /// Changes waiting for `keep`; `nil` when there are none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<OutputsPending>,
    /// Why the last `set` or `keep` failed or was undone, or which screen has not changed back yet, for
    /// showing to the user; `nil` when all is well. A countdown that runs out is no error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One connected screen.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OutputEntry {
    /// Connector name, e.g. `"eDP-1"`, as in `mantle.screens`. The actions take it.
    pub name: String,
    /// The compositor's description, usually make and model; may be empty.
    pub description: String,
    /// `false` for a screen turned off by configuration, which `mantle.screens` leaves out.
    pub enabled: bool,
    /// Modes the screen offers, `"2560x1440@143.998"` each, as `set` takes them. A virtual screen lists only its own and takes
    /// any other.
    #[cfg_attr(feature = "schema", schemars(example = ["1920x1080@60.000"]))]
    pub modes: Vec<String>,
    /// The mode in use, spelled as in `modes`; `nil` while disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(example = "1920x1080@60.000"))]
    pub mode: Option<String>,
    /// The scale in use; `nil` while disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// Whether the panel is lit; `nil` while disabled, and on niri, which only blanks all
    /// screens at once and does not say whether it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power: Option<bool>,
    /// What `keep` saved for this screen; `nil` when nothing is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<OutputSettings>,
}

/// Changes on screen that revert unless kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OutputsPending {
    /// The screens changed.
    pub names: Vec<String>,
    /// Whole seconds until they revert.
    pub seconds_left: u64,
}

/// Settings of one screen; an absent one is left as it is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct OutputSettings {
    /// `"WIDTHxHEIGHT"` or `"WIDTHxHEIGHT@HZ"`, one of the screen's `modes`. Without `@HZ`, the fastest.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(example = "1920x1080@60.000"))]
    pub mode: Option<String>,
    /// `0.25` to `10`. The compositor may round it slightly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// `false` turns the screen off and moves its windows away; it goes with neither `mode` nor `scale`.
    /// `true` turns one that was kept off back on with its kept mode and scale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}
