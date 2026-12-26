//! `mantle.greeter` snapshot payload.

use serde::Serialize;

use super::conversation::{PamNotice, PamPrompt};

/// `mantle.greeter`'s payload: one greetd login, from the user name to the started session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GreeterState {
    /// greetd started this shell: `$GREETD_SOCK` is set. Every action is ignored otherwise.
    pub available: bool,
    /// Current login ID. The renderer binds typed answers to it automatically. Changes with each `login` and is empty without one.
    pub request_id: String,
    /// The account `login` named; empty without one.
    pub user: String,
    /// The question greetd's PAM waits on, as on `mantle.lock`. `nil` until a submit or `begin` starts it.
    pub prompt: Option<PamPrompt>,
    /// PAM's info and error lines, as on `mantle.lock`, but those from before the first prompt, such
    /// as a lockout, stay past the first answer.
    pub messages: Vec<PamNotice>,
    /// An answer is with PAM, or typed before its prompt and held for it.
    pub authenticating: bool,
    /// PAM accepted the user: `start_session` works now.
    pub authenticated: bool,
    /// greetd has been asked to start a session. Mantle exits once it accepts.
    pub starting: bool,
    /// Drawable reason for the last failure. The next submit tries the same user again.
    pub error: String,
    /// Installed sessions sorted by id, without `Hidden` and `NoDisplay` ones, those whose `TryExec`
    /// program is missing, those someone but root can edit, and X11 ones when `startx` is missing.
    pub sessions: Vec<GreeterSession>,
}

/// One file from a `wayland-sessions` or `xsessions` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GreeterSession {
    /// For `start_session`, and stable enough to remember, e.g. `"wayland-sessions/niri"`.
    pub id: String,
    pub name: String,
}
