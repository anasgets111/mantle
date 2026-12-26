//! Notifications capability (`mantle.notifications`, ADR-0033). Hosts
//! `org.freedesktop.Notifications` with a 1000-item FIFO, a 200-item newest-first feed view, global
//! DND, and a Lua-configured per-urgency PipeWire sound registry. `sound-file` overrides a tier
//! default for one notification; `suppress-sound` or a `set_app_muted` app wins; `sound-name`
//! picks a freedesktop theme sound in place of a registered tier default.
//!
//! Like `tray`, a controller owns writes, degrades to inert without the session bus, and
//! delegates decisions to pure helpers. Queue/DND are global Supervisor state (ADR-0033), not
//! per-generation; there is no `reset_registrations`.

pub use shared::state::notifications::{Notification, NotificationAction, NotificationSpan, NotificationsState};

pub mod actions;
pub mod controller;
mod hints;
pub mod icon;
pub mod markup;
pub mod queue;
pub mod sound;

pub use controller::NotificationsController;
use shared::action::NotificationsAction;
use shared::state::notifications::Urgency;
pub use sound::run_sound_player;

/// Dispatch (ADR-0037): signal-emitting `dismiss`/`invoke_action`/`reply` use `tokio::spawn`
/// (ADR-0029); locked state writes run inline (ADR-0033).
pub fn dispatch(controller: &NotificationsController, envelope: &shared::CommandEnvelope) {
    let Some(action) = crate::parse_action::<NotificationsAction>(&envelope.params) else { return };
    let spawned = controller.clone();
    match action {
        NotificationsAction::Dismiss { id } => {
            crate::task::spawn(async move { spawned.dismiss(id).await });
        }
        NotificationsAction::InvokeAction { id, key } => {
            // Now, not in the task: the token's frame is read right after this command.
            let token = controller.expect_token(id);
            crate::task::spawn(async move { spawned.invoke_action(id, key, token).await });
        }
        NotificationsAction::Reply { id, text } => {
            crate::task::spawn(async move { spawned.reply(id, text).await });
        }
        NotificationsAction::SetSound { urgency, path } => controller.set_sound(urgency, &path),
        NotificationsAction::SetDnd { enabled } => controller.set_dnd(enabled),
        NotificationsAction::SetQuiet { enabled } => controller.set_quiet(enabled),
        NotificationsAction::SetAppMuted { app, muted } => controller.set_app_muted(app, muted),
        NotificationsAction::HoldExpiry { seconds } => controller.hold_expiry(seconds),
    }
}

pub const NOTIFICATIONS_BUS_NAME: &str = "org.freedesktop.Notifications";
pub const NOTIFICATIONS_OBJECT_PATH: &str = "/org/freedesktop/Notifications";

/// Property caps (ADR-0033), measured in bytes and truncated at UTF-8 boundaries.
const MAX_APP_NAME_BYTES: usize = 64;
const MAX_SUMMARY_BYTES: usize = 128;
const MAX_BODY_BYTES: usize = 4096;
/// Bytes one parsed body may take as JSON, since each span repeats its `href` and an `<img>` symlink
/// can resolve to a longer path. With [`MAX_PATH_BYTES`] it keeps a full feed under
/// [`shared::framing::MAX_FRAME_LEN`], which `the_largest_feed_fits_in_one_frame` proves.
const MAX_BODY_JSON_BYTES: usize = 32 * 1024;
/// Longest image, icon or sound path accepted; an entry carries two outside its body.
const MAX_PATH_BYTES: usize = 1024;

/// Action caps (ADR-0090): unprivileged session-bus input is drawn by config. Eight is well past a
/// typical card's three; labels are capped tighter than summaries.
const MAX_ACTIONS: usize = 8;
const MAX_ACTION_LABEL_BYTES: usize = 64;
/// A key round-trips in `ActionInvoked`, so one past this is dropped rather than truncated.
const MAX_ACTION_KEY_BYTES: usize = 256;

/// Theme name from `app_icon` (ADR-0091), capped like the short identifier `app_name`.
const MAX_APP_ICON_NAME_BYTES: usize = MAX_APP_NAME_BYTES;

/// `desktop-entry` cap (ADR-0101). Reverse-DNS ids top out around 40 bytes; use the summary cap.
const MAX_DESKTOP_ENTRY_BYTES: usize = MAX_SUMMARY_BYTES;
/// Reply placeholder cap (ADR-0101), matching a drawn action label.
const MAX_REPLY_PLACEHOLDER_BYTES: usize = MAX_ACTION_LABEL_BYTES;

/// Backing FIFO cap and `notifications.feed` view size (ADR-0033).
const NOTIFICATION_QUEUE_CAP: usize = 1000;
const NOTIFICATION_FEED_VIEW: usize = 200;

/// Raw image-data dimension cap.
const MAX_IMAGE_DIMENSION: i32 = 128;

/// Server default for `expire_timeout == -1`, matching mako/dunst (ADR-0033).
const DEFAULT_EXPIRE_MS: u64 = 5000;

/// `GetCapabilities`'s exact 10 strings (ADR-0033). Only `icon-multi` is absent because `Notify`
/// has no multi-size wire field. `sound` honors `sound-file`, `sound-name` and the tier default via
/// [`queue::should_play_sound`].
const NOTIFICATIONS_CAPABILITIES: [&str; 10] = [
    "action-icons",
    "actions",
    "body",
    "body-hyperlinks",
    "body-images",
    "body-markup",
    "icon-static",
    "persistence",
    "sound",
    "inline-reply",
];

/// Shared by submodule tests.
#[cfg(test)]
mod test_support {
    use super::{Notification, NotificationSpan, Urgency};

    /// Builds a text span from plain arguments.
    pub(super) fn text(text: &str, bold: bool, italic: bool, underline: bool, href: Option<&str>) -> NotificationSpan {
        NotificationSpan::Text { text: text.to_string(), bold, italic, underline, href: href.map(str::to_string) }
    }

    pub(super) fn sample_notification(id: u32, image_path: Option<&str>) -> Notification {
        Notification {
            id,
            timestamp: 0,
            app_name: "app".to_string(),
            summary: "summary".to_string(),
            body: vec![text("body", false, false, false, None)],
            image_path: image_path.map(str::to_string),
            app_icon: None,
            urgency: Urgency::Normal,
            expired: false,
            transient: false,
            desktop_entry: None,
            has_reply: false,
            reply_placeholder: None,
            actions: Vec::new(),
            has_default_action: false,
            resident: false,
            incarnation: 0,
            sender: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::{snapshot_frame_len, worst_case_text};

    /// Proof that no set of notifications can push `mantle.notifications` past the 16 MiB frame cap:
    /// a full feed with every string at its cap in characters JSON escapes to six bytes.
    #[test]
    fn the_largest_feed_fits_in_one_frame() {
        let entry = |body| Notification {
            id: u32::MAX,
            timestamp: i64::MIN,
            app_name: worst_case_text(MAX_APP_NAME_BYTES),
            summary: worst_case_text(MAX_SUMMARY_BYTES),
            body,
            image_path: Some(worst_case_text(MAX_PATH_BYTES)),
            app_icon: Some(worst_case_text(MAX_PATH_BYTES)),
            urgency: Urgency::Critical,
            expired: false,
            transient: false,
            desktop_entry: Some(worst_case_text(MAX_DESKTOP_ENTRY_BYTES)),
            has_reply: false,
            reply_placeholder: Some(worst_case_text(MAX_REPLY_PLACEHOLDER_BYTES)),
            actions: vec![
                NotificationAction {
                    key: worst_case_text(MAX_ACTION_KEY_BYTES),
                    label: worst_case_text(MAX_ACTION_LABEL_BYTES),
                    icon_name: Some(worst_case_text(MAX_ACTION_KEY_BYTES)),
                };
                MAX_ACTIONS
            ],
            has_default_action: false,
            resident: false,
            incarnation: 0,
            sender: None,
        };
        let href = worst_case_text(MAX_BODY_BYTES / 2);
        let body = icon::sanitize_body(&format!(r#"<a href="{href}">{}"#, "<b>x</b>y".repeat(MAX_BODY_BYTES)), &[]);
        let body_len = serde_json::to_vec(&body).unwrap().len();
        // The brackets, less the last span's comma.
        assert!(body_len <= MAX_BODY_JSON_BYTES + 1, "a body of {body_len} bytes");

        let state = NotificationsState { feed: vec![entry(body); NOTIFICATION_FEED_VIEW], dnd: false };
        // Padded as if every body had spent its whole budget.
        let len = snapshot_frame_len(shared::Capability::Notifications, &state)
            + NOTIFICATION_FEED_VIEW * (MAX_BODY_JSON_BYTES + 1 - body_len);
        assert!(len < shared::framing::MAX_FRAME_LEN, "{len} bytes");
    }
}
