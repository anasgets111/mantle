//! [`NotificationsController`], the D-Bus interface, write dispatcher, and state owner.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use enumflags2::BitFlags;
use futures_util::StreamExt;
use shared::{debug, warn};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{oneshot, watch};
// Use tokio's clock: deadlines move with `tokio::time::pause`, so countdowns test without sleeping.
use tokio::time::Instant;
use zbus::fdo::RequestNameFlags;

use super::actions::{declares_action, is_answerable, parse_actions};
use super::hints::{Hints, desktop_entry_from_hint, reply_placeholder_from_hint, urgency_from_hint_byte};
use super::icon::{
    RawImageData, default_trusted_icon_roots, delete_icon_file, encode_image_data_to_png, hint_path,
    image_data_is_valid, resolve_app_icon, sanitize_body, split_image_path_hint, validate_trusted_path, write_icon_png,
};
use super::queue::{
    Expiry, QueueCleanup, expire_entry, feed_view, find_expiring_entry, remove_by_id, replace_or_push, resolve_expiry,
    resolve_notification_id, should_play_sound,
};
use super::sound::{SoundSender, default_trusted_sound_roots, resolve_sound_name};
use super::{
    MAX_APP_NAME_BYTES, MAX_SUMMARY_BYTES, NOTIFICATIONS_BUS_NAME, NOTIFICATIONS_CAPABILITIES,
    NOTIFICATIONS_OBJECT_PATH, Notification, NotificationsState, Urgency,
};
use crate::capabilities::truncate_utf8_bytes;
use crate::capabilities::{Dict, epoch_seconds, name_departures};

struct NotificationsQueueState {
    queue: VecDeque<Notification>,
    next_id: u32,
    next_incarnation: u64,
    dnd: bool,
    quiet: bool,
    sound_registry: HashMap<Urgency, PathBuf>,
    muted_apps: HashSet<String>,
    /// Expiry task per live notification, with its incarnation; aborted on replace, removal and eviction.
    timers: HashMap<u32, (u64, tokio::task::AbortHandle)>,
    /// `invoke_action`s waiting for their activation token, by notification, in call order.
    tokens: HashMap<u32, VecDeque<oneshot::Sender<Option<String>>>>,
}

impl NotificationsQueueState {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            next_id: 1,
            next_incarnation: 1,
            dnd: false,
            quiet: false,
            sound_registry: HashMap::new(),
            muted_apps: HashSet::new(),
            timers: HashMap::new(),
            tokens: HashMap::new(),
        }
    }

    /// Aborts `id`'s expiry task, if any.
    fn cancel_timer(&mut self, id: u32) {
        if let Some((_, handle)) = self.timers.remove(&id) {
            handle.abort();
        }
    }

    /// [`remove_by_id`] plus the removed entry's timer.
    fn remove(&mut self, id: u32) -> Option<Notification> {
        self.cancel_timer(id);
        remove_by_id(&mut self.queue, id)
    }
}

/// `NotificationClosed.reason`: the freedesktop Notifications spec's values plus ADR-0033's
/// reserved `4` for an entry the server drops: FIFO eviction, or the shell stopping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    ClosedByMethod = 3,
    Evicted = 4,
}

// `NotificationsController` is both the exported `org.freedesktop.Notifications` object and the
// cheap-clone handle `main.rs` holds for write dispatch. Unlike `tray`'s split, one type
// serves both roles here.
#[derive(Clone)]
pub struct NotificationsController {
    /// Live connection when this process owns `org.freedesktop.Notifications` or waits for it; `None` makes
    /// signals no-ops while queue/DND/sound state remains functional.
    connection: Option<zbus::Connection>,
    state: Arc<Mutex<NotificationsQueueState>>,
    events: UnboundedSender<()>,
    sound_tx: SoundSender,
    trusted_roots: Arc<[PathBuf]>,
    sound_roots: Arc<[PathBuf]>,
    /// Deadline stopping all expiry countdowns, or `None` (ADR-0094). A `watch` wakes spawned
    /// countdowns when it changes; a queue field would only be seen on their next check.
    expiry_hold: watch::Sender<Option<Instant>>,
    /// Held across a config action's signals, so a `dismiss` after an `invoke_action` that waits for its
    /// token cannot close the notification first.
    signals: Arc<tokio::sync::Mutex<()>>,
}

impl NotificationsController {
    /// Exports at [`NOTIFICATIONS_OBJECT_PATH`] before requesting the bus name so calls arriving as
    /// soon as ownership is granted find the object. Queues behind an existing `mako`/`dunst` owner and
    /// takes over when it exits.
    pub async fn new(connection: zbus::Connection, events: UnboundedSender<()>, sound_tx: SoundSender) -> Self {
        let mut controller = Self { connection: Some(connection.clone()), ..Self::inert(events, sound_tx) };
        if let Err(err) = connection.object_server().at(NOTIFICATIONS_OBJECT_PATH, controller.clone()).await {
            warn!(
                "failed to export {NOTIFICATIONS_BUS_NAME} at {NOTIFICATIONS_OBJECT_PATH}: {err}; \
                 disabling the D-Bus server for this run"
            );
            controller.connection = None;
            return controller;
        }
        let kept = "buttons of apps that quit stay";
        let departures = match zbus::fdo::DBusProxy::new(&connection).await {
            Ok(dbus) => name_departures(&dbus, kept).await,
            Err(err) => {
                warn!("failed to bind the bus; {kept}: {err}");
                None
            }
        };
        if let Some(mut departures) = departures {
            let controller = controller.clone();
            crate::task::spawn(async move {
                while let Some(left) = departures.next().await {
                    if let Ok(left) = left.args() {
                        controller.sender_left(left.name());
                    }
                }
            });
        }
        match connection.request_name_with_flags(NOTIFICATIONS_BUS_NAME, BitFlags::<RequestNameFlags>::empty()).await {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => return controller,
            // Queued: the bus hands the name over when the other daemon exits.
            Ok(_) => {
                warn!("another notification daemon owns {NOTIFICATIONS_BUS_NAME}; taking over once it exits");
                return controller;
            }
            Err(err) => {
                warn!("RequestName({NOTIFICATIONS_BUS_NAME}) failed: {err}; disabling the D-Bus server for this run");
            }
        }
        if let Err(err) = connection.object_server().remove::<Self, _>(NOTIFICATIONS_OBJECT_PATH).await {
            warn!("failed to withdraw {NOTIFICATIONS_BUS_NAME} at {NOTIFICATIONS_OBJECT_PATH}: {err}");
        }
        controller.connection = None;
        controller
    }

    /// No D-Bus connection but working queue/DND/sound state, used when the session bus is absent.
    /// Writes still work; only signals and D-Bus `Notify` are unavailable.
    pub fn inert(events: UnboundedSender<()>, sound_tx: SoundSender) -> Self {
        Self {
            connection: None,
            state: Arc::new(Mutex::new(NotificationsQueueState::new())),
            events,
            sound_tx,
            trusted_roots: default_trusted_icon_roots().into(),
            sound_roots: default_trusted_sound_roots().into(),
            expiry_hold: watch::Sender::new(None),
            signals: Arc::default(),
        }
    }

    /// The emitter for this daemon's signals, or `None` without the bus name. The path is a valid
    /// constant, so `SignalEmitter::new` cannot fail.
    fn emitter(&self) -> Option<zbus::object_server::SignalEmitter<'_>> {
        zbus::object_server::SignalEmitter::new(self.connection.as_ref()?, NOTIFICATIONS_OBJECT_PATH).ok()
    }

    async fn emit_notification_closed(&self, id: u32, reason: CloseReason) {
        if let Some(emitter) = self.emitter() {
            let _ = Self::notification_closed(&emitter, id, reason as u32).await;
        }
    }

    async fn emit_activation_token(&self, id: u32, token: String) {
        if let Some(emitter) = self.emitter() {
            let _ = Self::activation_token(&emitter, id, token).await;
        }
    }

    async fn emit_action_invoked(&self, id: u32, action_key: String) {
        if let Some(emitter) = self.emitter() {
            let _ = Self::action_invoked(&emitter, id, action_key).await;
        }
    }

    /// The reply half of [`NotificationsController::emit_action_invoked`].
    async fn emit_notification_replied(&self, id: u32, text: String) {
        if let Some(emitter) = self.emitter() {
            let _ = Self::notification_replied(&emitter, id, text).await;
        }
    }

    /// `Notify`'s attached picture as a final path: `image-data`, else `image-path`, else `icon_data`.
    /// Raw image data is checked, PNG encoded, and spooled to SHM; `image-path` uses the body-image
    /// trust boundary. The positional application icon is separate and handled by
    /// [`resolve_app_icon`] (ADR-0091).
    fn resolve_and_spool_image(
        &self,
        id: u32,
        image_data: Option<RawImageData>,
        image_path: Option<String>,
        icon_data: Option<RawImageData>,
    ) -> Option<String> {
        if image_data.is_none()
            && let Some(path) = image_path.filter(|path| !path.is_empty())
        {
            return validate_trusted_path(hint_path(&path), &self.trusted_roots)
                .map(|path| path.to_string_lossy().into_owned());
        }
        spool_raw_image(id, &image_data.or(icon_data)?)
    }

    /// Fires after a scheduled duration. `id` plus `incarnation` identifies the `Notify` content;
    /// [`expire_entry`] silently rejects stale replacement timers. Ordinary expiry retires the
    /// entry for history (ADR-0100) and sends no signal: clients forget a closed id, so its actions,
    /// reply and updates work only while it stays open (ADR-0437). A `transient` entry is removed and
    /// closed with reason 1.
    async fn expire(&self, id: u32, incarnation: u64) {
        let outcome = {
            let mut state = self.state.lock().expect("mutex poisoned");
            // This task is finishing: drop its own entry, never a replacement's.
            if state.timers.get(&id).is_some_and(|timer| timer.0 == incarnation) {
                state.timers.remove(&id);
            }
            expire_entry(&mut state.queue, id, incarnation)
        };
        let Some(outcome) = outcome else { return };
        if let Expiry::Removed { image_path } = outcome {
            if let Some(path) = image_path {
                schedule_icon_deletion(path);
            }
            self.emit_notification_closed(id, CloseReason::Expired).await;
        }
        let _ = self.events.send(());
    }

    /// Closes everything still queued as the shell stops. Clients do not notice the server leaving, and
    /// the next run hands out the same ids again (ADR-0437).
    pub async fn close_all(&self) {
        let open = std::mem::take(&mut self.state.lock().expect("mutex poisoned").queue);
        for notification in open {
            self.emit_notification_closed(notification.id, CloseReason::Evicted).await;
        }
    }

    /// `notifications:dismiss(id)` removes the entry, lets its expiry task no-op on
    /// recheck, emits `NotificationClosed(..., Dismissed)`, and pushes state. Unknown ids no-op.
    pub async fn dismiss(&self, id: u32) {
        let _signals = self.signals.lock().await;
        let removed = self.state.lock().expect("mutex poisoned").remove(id);
        if removed.is_none() {
            debug!("dismiss({id}) ignored: no notification with that id is currently queued");
            return;
        }
        self.retire(id, removed, CloseReason::Dismissed).await;
    }

    /// Tail of every removal: deletes the spooled icon, emits `NotificationClosed` when something
    /// was removed, then pushes state.
    async fn retire(&self, id: u32, removed: Option<Notification>, reason: CloseReason) {
        if let Some(removed) = removed {
            if let Some(path) = removed.image_path {
                schedule_icon_deletion(path);
            }
            self.emit_notification_closed(id, reason).await;
        }
        let _ = self.events.send(());
    }

    /// Reply/action gate: `Some(removed)` when the signal should fire, where `removed` is `None` for
    /// a `resident` entry that stays.
    fn take_unless_resident(
        &self,
        id: u32,
        call: &str,
        accepts: impl FnOnce(&Notification) -> bool,
        refusal: &str,
    ) -> Option<Option<Notification>> {
        let mut state = self.state.lock().expect("mutex poisoned");
        match state.queue.iter().position(|n| n.id == id) {
            Some(index) if !accepts(&state.queue[index]) => {
                debug!("{call} ignored: {refusal}");
                None
            }
            Some(index) if state.queue[index].resident => Some(None),
            Some(_) => Some(state.remove(id)),
            None => {
                debug!("{call} ignored: no notification with that id is currently queued");
                None
            }
        }
    }

    /// `notifications:reply(id, text)` requires `has_reply`, emits `NotificationReplied(id, text)`,
    /// then removes unless `resident` is set, as [`NotificationsController::invoke_action`] does
    /// for a button. Unknown/no-reply ids log/no-op.
    ///
    /// The text rides its own signal rather than an encoded `ActionInvoked` key; ADR-0033's
    /// amendment says why. `Dismissed` rather than `ClosedByMethod`, because a sent reply is the
    /// user finishing with the notification.
    pub async fn reply(&self, id: u32, text: String) {
        let _signals = self.signals.lock().await;
        let outcome = self.take_unless_resident(
            id,
            &format!("reply({id}, ...)"),
            |n| n.has_reply,
            "that notification does not accept an inline reply",
        );
        let Some(removed) = outcome else { return };
        self.emit_notification_replied(id, text).await;
        self.retire(id, removed, CloseReason::Dismissed).await;
    }

    /// `notifications:invoke_action(id, key)` (ADR-0090) validates that the sender declared
    /// `key`, emits `ActionInvoked`, then removes unless `resident` is set. It checks rather than
    /// forwards unknown keys because a key the sender never offered means nothing to it. Unknown
    /// keys log/no-op; non-resident removal also emits `NotificationClosed`.
    ///
    /// `ActivationToken` goes first when `token` brings one (ADR-0439); past [`TOKEN_WAIT`] the
    /// action goes without.
    pub async fn invoke_action(&self, id: u32, key: String, token: oneshot::Receiver<Option<String>>) {
        let _signals = self.signals.lock().await;
        let outcome = self.take_unless_resident(
            id,
            &format!("invoke_action({id}, {key:?})"),
            |n| declares_action(n, &key),
            "that notification declares no such action",
        );
        let Some(removed) = outcome else { return };
        if let Ok(Ok(Some(token))) = tokio::time::timeout(TOKEN_WAIT, token).await {
            self.emit_activation_token(id, token).await;
        }
        self.emit_action_invoked(id, key).await;
        self.retire(id, removed, CloseReason::ClosedByMethod).await;
    }

    /// The token the Renderer sends after an `invoke_action` on `id`.
    pub(super) fn expect_token(&self, id: u32) -> oneshot::Receiver<Option<String>> {
        let (sender, token) = oneshot::channel();
        self.state.lock().expect("mutex poisoned").tokens.entry(id).or_default().push_back(sender);
        token
    }

    /// `RendererFrame::ActivationToken`: hands `token` to `id`'s oldest action still waiting.
    pub fn activation_token_arrived(&self, id: u32, mut token: Option<String>) {
        let mut state = self.state.lock().expect("mutex poisoned");
        let Some(waiting) = state.tokens.get_mut(&id) else { return };
        while let Some(sender) = waiting.pop_front() {
            match sender.send(token) {
                Ok(()) => break,
                Err(unsent) => token = unsent,
            }
        }
        if waiting.is_empty() {
            state.tokens.remove(&id);
        }
    }

    /// `notifications:set_sound(urgency, path)` (ADR-0033) registers an existing file under the
    /// sound roots, or clears `urgency` on `""`; invalid/untrusted paths log.
    pub fn set_sound(&self, urgency: Urgency, path: &str) {
        if path.is_empty() {
            self.state.lock().expect("mutex poisoned").sound_registry.remove(&urgency);
            return;
        }
        match validate_trusted_path(path, &self.sound_roots) {
            Some(validated) => {
                self.state.lock().expect("mutex poisoned").sound_registry.insert(urgency, validated);
            }
            None => debug!("set_sound({urgency:?}, {path:?}) ignored: not a trusted, existing sound file path"),
        }
    }

    /// `notifications:set_dnd(enabled)` (ADR-0033) flips the global sound gate; feed is unchanged.
    pub fn set_dnd(&self, enabled: bool) {
        self.state.lock().expect("mutex poisoned").dnd = enabled;
        let _ = self.events.send(());
    }

    /// `notifications:set_quiet(enabled)` gates sound like DND, for a config's own rules (locked,
    /// displays off); not in the snapshot, so it never shows as the user's DND.
    pub fn set_quiet(&self, enabled: bool) {
        self.state.lock().expect("mutex poisoned").quiet = enabled;
    }

    /// `notifications:set_app_muted(app, muted)` silences an app that plays its own sound (ADR-0033).
    pub fn set_app_muted(&self, app: String, muted: bool) {
        let mut state = self.state.lock().expect("mutex poisoned");
        if muted {
            state.muted_apps.insert(app);
        } else {
            state.muted_apps.remove(&app);
        }
    }

    /// `notifications:hold_expiry(seconds)` (ADR-0094) pauses all pending countdowns; `0` releases
    /// them. A deadline avoids a paused flag: a config that reloads, crashes, or misses an edge
    /// could otherwise pin the feed for the rest of the session. It self-releases, bounding the
    /// missed edge by [`MAX_EXPIRY_HOLD_SECS`]; configs can refresh a short hold from repeating
    /// events such as reply-field `on_change`.
    /// Not in [`NotificationsState`]: the config is the only writer and already knows its request.
    pub fn hold_expiry(&self, seconds: u64) {
        let until = (seconds > 0).then(|| Instant::now() + Duration::from_secs(seconds.min(MAX_EXPIRY_HOLD_SECS)));
        // Distinguish an intentional hold from a broken timer in logs.
        match until {
            Some(_) => debug!("expiry held for {}s", seconds.min(MAX_EXPIRY_HOLD_SECS)),
            None => debug!("expiry hold released"),
        }
        self.expiry_hold.send_replace(until);
    }

    /// Full re-derivation of `notifications.feed`/`notifications.dnd` from current state:
    /// synchronous, no D-Bus round trip needed.
    pub fn snapshot(&self) -> NotificationsState {
        let state = self.state.lock().expect("mutex poisoned");
        NotificationsState { feed: feed_view(&state.queue), dnd: state.dnd }
    }
}

/// Maximum single hold. A hold means somebody is interacting now; five minutes of continuous
/// interaction with one notification is past anything real. It bounds a config asking for a week.
pub const MAX_EXPIRY_HOLD_SECS: u64 = 300;

/// How long an action waits for its activation token. The Renderer always answers; this covers one that
/// died or a compositor that did not.
const TOKEN_WAIT: Duration = Duration::from_millis(500);

/// How long a spooled icon outlives its notification's removal. The renderer loads the file on
/// its next paint, which can land after a synchronous unlink, so a notification can lose the race
/// with its own removal. An icon re-requested minutes later is really gone; no delay helps that.
const ICON_DELETE_GRACE: Duration = Duration::from_secs(5);

/// Deletes `path` after [`ICON_DELETE_GRACE`], unless a later write took the same name: icons are
/// `notif-{id}.png` with no cache-busting, so a `replaces_id` inside the window overwrites in
/// place and deleting then would take the live icon. A moved mtime or length means back off.
fn schedule_icon_deletion(path: String) {
    let before = icon_stamp(&path);
    crate::task::spawn(async move {
        tokio::time::sleep(ICON_DELETE_GRACE).await;
        if icon_stamp(&path) == before {
            delete_icon_file(&path);
        }
    });
}

/// Mtime and length, the same identity a rewrite in place changes and a no-op read does not.
fn icon_stamp(path: &str) -> Option<(Option<SystemTime>, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len()))
}

/// Sleeps `remaining`, pausing for an ADR-0094 hold. Each expiring notification already has one
/// task, so pausing that sleep needs no queue deadline, shared state, re-arming, or second place
/// agreeing with [`expire_entry`]. Served time is banked: a 5s countdown held at 2s has 3s left,
/// not 0 or a restarted 5s.
async fn sleep_past_holds(mut holds: watch::Receiver<Option<Instant>>, mut remaining: Duration) {
    loop {
        let held_until = (*holds.borrow_and_update()).filter(|until| *until > Instant::now());
        if let Some(until) = held_until {
            // Wake on lapse, placement, or release, then re-evaluate.
            let _ = tokio::time::timeout_at(until, holds.changed()).await;
            continue;
        }
        let started = Instant::now();
        match tokio::time::timeout(remaining, holds.changed()).await {
            // No hold change before timeout: duration is served.
            Err(_elapsed) => return,
            Ok(moved) => {
                remaining = remaining.saturating_sub(started.elapsed());
                // Controller gone: no future holds, so finish in one sleep instead of spinning.
                if moved.is_err() {
                    tokio::time::sleep(remaining).await;
                    return;
                }
            }
        }
    }
}

fn spool_raw_image(id: u32, raw: &RawImageData) -> Option<String> {
    if !image_data_is_valid(raw) {
        debug!("rejected an image-data/icon_data hint for notification {id}: fails bounds checks");
        return None;
    }
    match encode_image_data_to_png(raw) {
        Ok(png_bytes) => match write_icon_png(id, &png_bytes) {
            Ok(path) => Some(path),
            Err(err) => {
                debug!("failed to spool icon PNG for notification {id}: {err}");
                None
            }
        },
        Err(err) => {
            debug!("failed to encode image-data for notification {id}: {err}");
            None
        }
    }
}

impl NotificationsController {
    /// `Notify` without its caller, which [`NotificationsController::adopt`] records.
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: Dict<Hints>,
        expire_timeout: i32,
    ) -> u32 {
        let Dict(hints) = hints;
        let app_name = truncate_utf8_bytes(&app_name, MAX_APP_NAME_BYTES);
        let summary = truncate_utf8_bytes(&summary, MAX_SUMMARY_BYTES);
        let body_spans = sanitize_body(&body, &self.trusted_roots);
        let urgency = urgency_from_hint_byte(hints.urgency);
        let parsed_actions = parse_actions(&actions, hints.action_icons.unwrap_or(false));
        let resident = hints.resident.unwrap_or(false);
        let transient = hints.transient.unwrap_or(false);
        let desktop_entry = desktop_entry_from_hint(hints.desktop_entry.as_deref());
        let reply_placeholder = reply_placeholder_from_hint(hints.reply_placeholder.as_deref());

        let image_data = hints.image_data.or(hints.image_data_deprecated);
        let (image_path, image_name) = split_image_path_hint(hints.image_path.or(hints.image_path_deprecated));
        // The positional argument wins where a sender set both: it says "this application's icon"
        // and nothing else, where the hint is a fallback from a field that meant a picture.
        let app_icon = (!app_icon.is_empty()).then_some(app_icon).or(image_name);
        let app_muted = {
            let state = self.state.lock().expect("mutex poisoned");
            state.muted_apps.contains(&app_name)
                || desktop_entry.as_ref().is_some_and(|entry| state.muted_apps.contains(entry))
        };
        let suppress_sound = app_muted || hints.suppress_sound.unwrap_or(false);

        let (id, incarnation) = {
            let mut state = self.state.lock().expect("mutex poisoned");
            let state = &mut *state;
            let id = resolve_notification_id(replaces_id, &app_name, &state.queue, &mut state.next_id);
            // The stamp expiry timers compare against replacements ([`find_expiring_entry`]).
            let incarnation = state.next_incarnation;
            state.next_incarnation = state.next_incarnation.wrapping_add(1);
            (id, incarnation)
        };
        let image_path = self.resolve_and_spool_image(id, image_data, image_path, hints.icon_data);
        let app_icon = resolve_app_icon(app_icon, &self.trusted_roots);
        debug!(2; "notification id={id} from {app_name:?} ({summary:?}) queued");

        let notification = Notification {
            id,
            timestamp: epoch_seconds(SystemTime::now()),
            app_name,
            summary,
            body: body_spans,
            image_path,
            app_icon,
            urgency,
            expired: false,
            transient,
            desktop_entry,
            has_reply: parsed_actions.has_reply,
            reply_placeholder,
            actions: parsed_actions.actions,
            has_default_action: parsed_actions.has_default,
            resident,
            incarnation,
            sender: None,
        };

        let cleanup = {
            let mut state = self.state.lock().expect("mutex poisoned");
            replace_or_push(&mut state.queue, notification)
        };
        match cleanup {
            Some(QueueCleanup::ReplacedImage(path)) => schedule_icon_deletion(path),
            Some(QueueCleanup::Evicted { id: evicted_id, image_path }) => {
                if let Some(path) = image_path {
                    schedule_icon_deletion(path);
                }
                // An eviction is a real close, not only icon cleanup.
                self.state.lock().expect("mutex poisoned").cancel_timer(evicted_id);
                self.emit_notification_closed(evicted_id, CloseReason::Evicted).await;
            }
            None => {}
        }
        let _ = self.events.send(());

        // One lock scope for spawn and insert, so a dismiss or an instant expiry cannot slip between.
        // ponytail: an expiry task lives until its notification leaves the queue, so tasks stay at the queue cap.
        let (silenced, tier_default_sound) = {
            let mut state = self.state.lock().expect("mutex poisoned");
            // A concurrent replace may have superseded this incarnation; its timer is not ours to touch.
            if find_expiring_entry(&state.queue, id, incarnation).is_some() {
                state.cancel_timer(id);
                if let Some(duration) = resolve_expiry(urgency, expire_timeout) {
                    let controller = self.clone();
                    let holds = self.expiry_hold.subscribe();
                    let task = crate::task::spawn(async move {
                        sleep_past_holds(holds, duration).await;
                        controller.expire(id, incarnation).await;
                    });
                    state.timers.insert(id, (incarnation, task.abort_handle()));
                }
            }
            (state.dnd || state.quiet, state.sound_registry.get(&urgency).cloned())
        };
        // Checked first: resolving a sound stats files under every trusted root.
        if !suppress_sound && should_play_sound(silenced, urgency) {
            let client_sound_file =
                hints.sound_file.and_then(|path| validate_trusted_path(hint_path(&path), &self.sound_roots));
            let named_sound = hints.sound_name.and_then(|name| resolve_sound_name(&name, &self.sound_roots));
            // A named sound only replaces a tier default the config registered (ADR-0033).
            let tier_sound = tier_default_sound.map(|tier| named_sound.unwrap_or(tier));
            if let Some(path) = client_sound_file.or(tier_sound) {
                let _ = self.sound_tx.try_send(path);
            }
        }

        id
    }

    /// Records `id`'s sender. One that quit before this is caught by asking; a later exit by the
    /// watcher in [`NotificationsController::new`].
    async fn adopt(&self, id: u32, sender: &zbus::names::UniqueName<'_>) {
        let answerable = {
            let mut state = self.state.lock().expect("mutex poisoned");
            let Some(entry) = state.queue.iter_mut().find(|entry| entry.id == id) else { return };
            entry.sender = Some(sender.to_string());
            is_answerable(entry)
        };
        let Some(connection) = self.connection.as_ref().filter(|_| answerable) else { return };
        let owned = async { zbus::fdo::DBusProxy::new(connection).await?.name_has_owner(sender.clone().into()).await };
        if matches!(owned.await, Ok(false)) {
            self.sender_left(sender);
        }
    }

    /// Withdraws the actions and reply of everything `sender` sent: nobody is left to hear them (ADR-0438).
    fn sender_left(&self, sender: &str) {
        let mut changed = false;
        for entry in &mut self.state.lock().expect("mutex poisoned").queue {
            if entry.sender.as_deref() == Some(sender) && is_answerable(entry) {
                entry.actions.clear();
                entry.has_default_action = false;
                entry.has_reply = false;
                changed = true;
            }
        }
        if changed {
            let _ = self.events.send(());
        }
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl NotificationsController {
    #[zbus(name = "Notify")]
    #[allow(clippy::too_many_arguments)]
    async fn notify_from(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: Dict<Hints>,
        expire_timeout: i32,
    ) -> u32 {
        let id = self.notify(app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout).await;
        if let Some(sender) = header.sender() {
            self.adopt(id, sender).await;
        }
        id
    }

    /// `CloseNotification(id)` removes the entry (if present) and emits `NotificationClosed(id,
    /// reason=ClosedByMethod)`. A `dismiss()` write command emits the same signal with
    /// `reason=Dismissed` instead: distinct wire callers of the same removal primitive
    /// ([`remove_by_id`]).
    #[zbus(name = "CloseNotification")]
    async fn close_notification(&self, id: u32) {
        let removed = self.state.lock().expect("mutex poisoned").remove(id);
        if removed.is_some() {
            self.retire(id, removed, CloseReason::ClosedByMethod).await;
        }
    }

    #[zbus(name = "GetCapabilities")]
    async fn get_capabilities(&self) -> Vec<String> {
        NOTIFICATIONS_CAPABILITIES.iter().map(|s| s.to_string()).collect()
    }

    #[zbus(name = "GetServerInformation")]
    async fn get_server_information(&self) -> (String, String, String, String) {
        ("mantle".to_string(), "mantle".to_string(), env!("CARGO_PKG_VERSION").to_string(), "1.2".to_string())
    }

    /// `reason` is [`CloseReason`] as its raw wire `u32` (the signal's D-Bus signature is fixed by
    /// the base spec): 1 = a `transient` entry expired, 2 = dismissed or replied to, 3 =
    /// `CloseNotification` or an invoked action, 4 = dropped by the 1000-entry cap (ADR-0033) or the
    /// shell stopping, a base-spec "undefined/reserved" value. An entry kept as history is still open
    /// and sends none (ADR-0437).
    #[zbus(signal, name = "NotificationClosed")]
    async fn notification_closed(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal, name = "ActionInvoked")]
    async fn action_invoked(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        action_key: String,
    ) -> zbus::Result<()>;

    /// Sent just before `ActionInvoked`: an `xdg-activation` token the app may raise its window with.
    #[zbus(signal, name = "ActivationToken")]
    async fn activation_token(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        activation_token: String,
    ) -> zbus::Result<()>;

    /// The KDE inline-reply extension's signal, which is what advertising `"inline-reply"`
    /// promises. Outside the base spec, so only a client that sent `x-kde-reply` is listening.
    #[zbus(signal, name = "NotificationReplied")]
    async fn notification_replied(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        text: String,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::super::icon::valid_rgba_image;
    use super::*;
    use crate::capabilities::test_support::{dispatcher, p2p_pair_serving, poll_until, private_bus, within};
    use serde_json::json;

    async fn notifications_proxy<'a>(connection: &'a zbus::Connection, destination: &'a str) -> zbus::Proxy<'a> {
        zbus::Proxy::new(connection, destination, NOTIFICATIONS_OBJECT_PATH, NOTIFICATIONS_BUS_NAME).await.unwrap()
    }

    fn test_channels() -> (UnboundedSender<()>, SoundSender) {
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (sound_tx, _sound_rx) = std::sync::mpsc::sync_channel(1);
        (events, sound_tx)
    }

    /// What the Renderer answers without a click.
    fn no_token() -> oneshot::Receiver<Option<String>> {
        let (sender, token) = oneshot::channel();
        sender.send(None).unwrap();
        token
    }

    /// `notify` from `app`, summarised as `app`, with no icon, body or hints.
    async fn notify_as(
        controller: &NotificationsController,
        app: &str,
        replaces: u32,
        actions: Vec<String>,
        timeout: i32,
    ) -> u32 {
        let hints = Dict(Hints::default());
        controller.notify(app.into(), replaces, String::new(), app.into(), String::new(), actions, hints, timeout).await
    }

    /// `new` exports the object before suspending on `RequestName`, so no call routed to the new
    /// owner can land before the path is registered.
    #[tokio::test]
    async fn new_exports_the_object_before_requesting_the_bus_name() {
        let bus = private_bus().await;
        let server = bus.connection().await;
        let client = bus.connection().await;
        let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
        let (events, sound_tx) = test_channels();

        let mut startup = std::pin::pin!(NotificationsController::new(server.clone(), events, sound_tx));
        let first_poll = std::future::poll_fn(|cx| std::task::Poll::Ready(startup.as_mut().poll(cx))).await;
        assert!(first_poll.is_pending(), "name claim awaits the bus daemon");
        assert!(!dbus.name_has_owner(NOTIFICATIONS_BUS_NAME.try_into().unwrap()).await.unwrap());
        assert!(
            server.object_server().interface::<_, NotificationsController>(NOTIFICATIONS_OBJECT_PATH).await.is_ok()
        );

        let unique = server.unique_name().unwrap().as_str();
        let controller = within(startup).await;
        assert!(controller.connection.is_some());
        let owner = dbus.get_name_owner(NOTIFICATIONS_BUS_NAME.try_into().unwrap()).await.unwrap();
        assert_eq!(owner.as_str(), unique);
        let info: (String, String, String, String) =
            notifications_proxy(&client, NOTIFICATIONS_BUS_NAME).await.call("GetServerInformation", &()).await.unwrap();
        assert_eq!(info.0, "mantle");
    }

    #[tokio::test]
    async fn the_name_is_taken_once_the_other_daemon_exits() {
        let bus = private_bus().await;
        let rival = bus.builder().name(NOTIFICATIONS_BUS_NAME).unwrap().build().await.unwrap();
        let (client, server) = (bus.connection().await, bus.connection().await);
        let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::new(server.clone(), events, sound_tx).await;
        let owner = dbus.get_name_owner(NOTIFICATIONS_BUS_NAME.try_into().unwrap()).await.unwrap();
        assert_eq!(owner.as_str(), rival.unique_name().unwrap().as_str());
        assert!(controller.connection.is_some(), "close and action signals must work after the takeover");

        // Its reply follows the bus passing the name on.
        rival.release_name(NOTIFICATIONS_BUS_NAME).await.unwrap();
        let hints = HashMap::<String, zbus::zvariant::Value<'_>>::new();
        notifications_proxy(&client, NOTIFICATIONS_BUS_NAME)
            .await
            .call::<_, _, u32>("Notify", &("app", 0u32, "", "hello", "", Vec::<String>::new(), &hints, 0i32))
            .await
            .unwrap();
        assert_eq!(controller.snapshot().feed.len(), 1);
    }

    #[tokio::test]
    async fn an_app_that_quits_takes_its_actions_and_nothing_else() {
        let bus = private_bus().await;
        let (events, mut pushed) = tokio::sync::mpsc::unbounded_channel();
        let (_, sound_tx) = test_channels();
        let controller = NotificationsController::new(bus.connection().await, events, sound_tx).await;
        let (quits, stays) = (bus.connection().await, bus.connection().await);
        let hints = HashMap::<String, zbus::zvariant::Value<'_>>::new();
        let mut ids = Vec::new();
        for app in [&quits, &stays] {
            let actions = vec!["default", "", "inline-reply", "Reply", "open", "Open"];
            let id: u32 = notifications_proxy(app, NOTIFICATIONS_BUS_NAME)
                .await
                .call("Notify", &("app", 0u32, "", "summary", "", actions, &hints, 0i32))
                .await
                .unwrap();
            ids.push(id);
        }
        let offers = |id: u32| {
            let feed = controller.snapshot().feed;
            let entry = feed.iter().find(|n| n.id == id).expect("the entry stays in the history");
            (entry.has_default_action, entry.has_reply, entry.actions.len())
        };
        assert_eq!((offers(ids[0]), offers(ids[1])), ((true, true, 1), (true, true, 1)));
        while pushed.try_recv().is_ok() {}

        let gone = quits.unique_name().unwrap().to_owned();
        quits.close().await.unwrap();
        within(pushed.recv()).await.unwrap();
        assert_eq!((offers(ids[0]), offers(ids[1])), ((false, false, 0), (true, true, 1)));

        controller.sender_left(&gone);
        assert!(pushed.try_recv().is_err(), "nothing left to withdraw");

        // Queued after its sender had already left, so no departure is still to come.
        for only in ["open", "default", "inline-reply"] {
            let late = notify_as(&controller, "app", 0, vec![only.into(), "Open".into()], 0).await;
            controller.adopt(late, &gone).await;
            assert_eq!(offers(late), (false, false, 0), "{only}");
        }
    }

    #[tokio::test]
    async fn a_closed_bus_leaves_the_daemon_inert() {
        let bus = private_bus().await;
        let server = bus.connection().await;
        server.clone().close().await.unwrap();
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::new(server.clone(), events, sound_tx).await;
        assert!(controller.connection.is_none());
        assert!(
            server.object_server().interface::<_, NotificationsController>(NOTIFICATIONS_OBJECT_PATH).await.is_err()
        );
        controller.set_dnd(true);
        assert!(controller.snapshot().dnd);
        controller.dismiss(1).await;
    }

    #[tokio::test]
    async fn a_different_app_name_gets_a_new_id_and_keeps_the_original_notification() {
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::inert(events, sound_tx);
        let notify = |app: &'static str, replaces| notify_as(&controller, app, replaces, vec![], 0);

        let first = notify("mail", 0).await;
        let second = notify("volume", first).await;
        assert_ne!(second, first);
        let feed = controller.snapshot().feed;
        assert_eq!(feed.len(), 2);
        assert_eq!((feed[1].id, feed[1].summary.as_str()), (first, "mail"));
    }

    /// Also: the live incarnation's expiry retires the entry, drops its timer and pushes state; a
    /// stale one, from content a replace superseded, touches nothing.
    #[tokio::test]
    async fn expiry_timers_do_not_outlive_replace_or_dismiss() {
        let (events, mut pushed) = tokio::sync::mpsc::unbounded_channel();
        let (sound_tx, _sound_rx) = std::sync::mpsc::sync_channel(1);
        let controller = NotificationsController::inert(events, sound_tx);
        let notify = |replaces: u32| notify_as(&controller, "app", replaces, vec![], 600_000);
        let handle = |id: u32| controller.state.lock().unwrap().timers[&id].1.clone();
        let first = notify(0).await;
        let replaced = handle(first);
        assert_eq!(notify(first).await, first);
        tokio::task::yield_now().await;
        assert!(replaced.is_finished(), "a replaced notification's timer must be aborted");
        assert!(!handle(first).is_finished());

        let second = notify(0).await;
        let dismissed = handle(second);
        controller.dismiss(second).await;
        tokio::task::yield_now().await;
        assert!(dismissed.is_finished(), "a dismissed notification's timer must be aborted");
        assert_eq!(controller.state.lock().unwrap().timers.len(), 1);

        let incarnation = controller.snapshot().feed[0].incarnation;
        while pushed.try_recv().is_ok() {}
        controller.expire(first, incarnation + 1).await;
        assert!(!controller.snapshot().feed[0].expired);
        assert!(controller.state.lock().unwrap().timers.contains_key(&first), "a stale expiry dropped the live timer");
        assert!(pushed.try_recv().is_err());
        controller.expire(first, incarnation).await;
        assert!(controller.snapshot().feed[0].expired);
        assert!(controller.state.lock().unwrap().timers.is_empty());
        assert!(pushed.try_recv().is_ok());

        assert_eq!(notify(first).await, first, "a retired id is still the sender's to update");
        assert!(!controller.snapshot().feed[0].expired);
        assert!(controller.state.lock().unwrap().timers.contains_key(&first), "the update gets its own countdown");
    }

    /// Each arm reaches its controller method: the inline ones change state at once, the spawned
    /// ones remove their notification.
    #[tokio::test]
    async fn dispatch_routes_every_action_to_the_controller() {
        let sounds = tempfile::tempdir().unwrap();
        let sound = sounds.path().join("message.oga");
        std::fs::write(&sound, b"").unwrap();
        let (events, sound_tx) = test_channels();
        let mut controller = NotificationsController::inert(events, sound_tx);
        controller.sound_roots = Arc::from([sounds.path().to_path_buf()]);
        let controller = &controller;
        let notify =
            |actions: &[&str]| notify_as(controller, "app", 0, actions.iter().map(|a| a.to_string()).collect(), 0);
        let (plain, button, replyable) =
            (notify(&[]).await, notify(&["open", "Open"]).await, notify(&["inline-reply", "Reply"]).await);
        let send = dispatcher(shared::Capability::Notifications, super::super::dispatch, controller);
        let state = || controller.state.lock().unwrap();

        send("set_sound", vec![json!("normal"), json!(sound.to_str().unwrap())]);
        assert!(state().sound_registry.contains_key(&Urgency::Normal));
        send("set_dnd", vec![json!(true)]);
        assert!(controller.snapshot().dnd);
        send("set_quiet", vec![json!(true)]);
        assert!(state().quiet);
        send("set_app_muted", vec![json!("vesktop"), json!(true)]);
        assert!(state().muted_apps.contains("vesktop"));
        send("hold_expiry", vec![json!(60)]);
        assert!(controller.expiry_hold.borrow().is_some());

        let gone = |id: u32| poll_until(move || (!controller.snapshot().feed.iter().any(|n| n.id == id)).then_some(()));
        // The single-threaded runtime runs spawned arms in order, so each removal proves the
        // refusal sent before it ran; a refusal `dismiss` would have accepted.
        let listed = || controller.snapshot().feed.iter().any(|n| n.id == plain);
        send("invoke_action", vec![json!(plain), json!("open")]);
        send("invoke_action", vec![json!(button), json!("open")]);
        controller.activation_token_arrived(button, None);
        gone(button).await;
        assert!(listed(), "plain declares no open action");
        send("reply", vec![json!(plain), json!("hi")]);
        send("reply", vec![json!(replyable), json!("hi")]);
        gone(replyable).await;
        assert!(listed(), "plain takes no reply");
        send("dismiss", vec![json!(plain)]);
        gone(plain).await;
    }

    #[tokio::test]
    async fn notify_and_close_notification_exchange_methods_and_signals_over_dbus() {
        let (events, sound_tx) = test_channels();
        let mut controller = NotificationsController::inert(events, sound_tx);
        let (client, server) =
            p2p_pair_serving(|peer| peer.serve_at(NOTIFICATIONS_OBJECT_PATH, controller.clone())).await;
        server
            .object_server()
            .interface::<_, NotificationsController>(NOTIFICATIONS_OBJECT_PATH)
            .await
            .unwrap()
            .get_mut()
            .await
            .connection = Some(server.clone());
        controller.connection = Some(server);

        let proxy = notifications_proxy(&client, NOTIFICATIONS_BUS_NAME).await;
        let mut invoked = proxy.receive_signal("ActionInvoked").await.unwrap();
        let mut closed = proxy.receive_signal("NotificationClosed").await.unwrap();
        let mut replied = proxy.receive_signal("NotificationReplied").await.unwrap();
        let hints = HashMap::<String, zbus::zvariant::Value<'_>>::new();
        let id: u32 = proxy
            .call("Notify", &("app", 0u32, "", "summary", "body", vec!["open", "Open"], &hints, 0i32))
            .await
            .unwrap();
        assert_eq!(controller.snapshot().feed.len(), 1);

        // The token precedes the action, and the dismiss after it waits for both.
        let mut signals = proxy.receive_all_signals().await.unwrap();
        let token = controller.expect_token(id);
        let ((), (), ()) =
            tokio::join!(controller.invoke_action(id, "open".into(), token), controller.dismiss(id), async {
                tokio::task::yield_now().await;
                controller.activation_token_arrived(id, Some("token".into()));
            });
        for expected in ["ActivationToken", "ActionInvoked", "NotificationClosed"] {
            let signal = within(signals.next()).await.unwrap();
            assert_eq!(signal.header().member().unwrap().as_str(), expected);
            if expected == "ActivationToken" {
                assert_eq!(signal.body().deserialize::<(u32, String)>().unwrap(), (id, "token".into()));
            }
        }
        let signal = within(invoked.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, String)>().unwrap(), (id, "open".into()));
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (id, 3));

        let next: u32 =
            proxy.call("Notify", &("app", 0u32, "", "next", "body", Vec::<String>::new(), &hints, 0i32)).await.unwrap();
        proxy.call::<_, _, ()>("CloseNotification", &(next,)).await.unwrap();
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (next, 3));
        assert!(controller.snapshot().feed.is_empty());

        let replyable: u32 = proxy
            .call("Notify", &("app", 0u32, "", "chat", "body", vec!["inline-reply", "Reply"], &hints, 0i32))
            .await
            .unwrap();
        controller.reply(replyable, "hi".into()).await;
        let signal = within(replied.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, String)>().unwrap(), (replyable, "hi".into()));
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (replyable, 2));

        // Signals keep their order, so an early or second close would be read in place of the next one.
        let retired = notify_as(&controller, "app", 0, vec!["open".into(), "Open".into()], 600_000).await;
        controller.expire(retired, controller.snapshot().feed[0].incarnation).await;
        assert!(controller.snapshot().feed[0].expired);
        controller.invoke_action(retired, "open".into(), no_token()).await;
        let signal = within(invoked.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, String)>().unwrap(), (retired, "open".into()));
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (retired, 3), "expiry closed a kept entry");

        let hints = Dict(Hints { transient: Some(true), ..Hints::default() });
        let transient = controller
            .notify("app".into(), 0, String::new(), "popup".into(), String::new(), vec![], hints, 600_000)
            .await;
        controller.expire(transient, controller.snapshot().feed[0].incarnation).await;
        assert!(controller.snapshot().feed.is_empty());
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (transient, 1));

        let open = notify_as(&controller, "app", 0, vec![], 0).await;
        controller.close_all().await;
        assert!(controller.snapshot().feed.is_empty());
        let signal = within(closed.next()).await.unwrap();
        assert_eq!(signal.body().deserialize::<(u32, u32)>().unwrap(), (open, 4));
    }

    #[tokio::test(start_paused = true)]
    async fn an_action_goes_without_a_token_that_never_comes_and_tokens_pass_over_calls_that_gave_up() {
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::inert(events, sound_tx);
        let id = notify_as(&controller, "app", 0, vec!["open".into(), "Open".into()], 0).await;
        let started = Instant::now();
        controller.invoke_action(id, "open".into(), controller.expect_token(id)).await;
        assert_eq!(started.elapsed(), TOKEN_WAIT);
        assert!(controller.snapshot().feed.is_empty(), "the action went");

        // The call above is still queued, given up; the next token is not lost on it.
        let (first, second) = (controller.expect_token(id), controller.expect_token(id));
        controller.activation_token_arrived(id, Some("a".into()));
        controller.activation_token_arrived(id, None);
        assert_eq!((first.await, second.await), (Ok(Some("a".into())), Ok(None)));
        assert!(controller.state.lock().unwrap().tokens.is_empty());
    }

    /// Paused tokio time makes this exact and instant.
    #[tokio::test(start_paused = true)]
    async fn the_countdown_serves_its_duration_around_holds_placed_extended_or_released() {
        let secs = Duration::from_secs;
        // (label, hold at start, wait before the clock starts, (change at, hold then) mid-countdown, expected elapsed)
        let cases = [
            ("an unheld countdown runs for exactly its duration", None, Duration::ZERO, None, secs(5)),
            // A hold at 2s of 5 leaves 3s to serve, so the card outlives the pointer resting on it.
            (
                "a hold stops the clock and the time already served is banked",
                None,
                Duration::ZERO,
                Some((secs(2), Some(secs(60)))),
                // 2 served, 60 held, 3 left.
                secs(65),
            ),
            // `hold_expiry(0)` releases early rather than waiting out the original deadline.
            (
                "releasing a hold resumes the countdown at once: 4 held, then the full 5, none served first",
                Some(secs(600)),
                Duration::ZERO,
                Some((secs(4), None)),
                secs(9),
            ),
            // Repeated events such as reply `on_change` extend the deadline; the later hold must win.
            (
                "a second hold extends the first: 8 + 10 held, then the full 5",
                Some(secs(10)),
                Duration::ZERO,
                Some((secs(8), Some(secs(10)))),
                secs(23),
            ),
            // An already-lapsed deadline is not a hold; without this check stale values would stop time.
            ("a lapsed hold does not stop the clock", Some(Duration::from_millis(1)), secs(1), None, secs(5)),
        ];
        for (label, initial, wait, change, expected) in cases {
            let holds = Arc::new(watch::Sender::new(initial.map(|hold| Instant::now() + hold)));
            tokio::time::sleep(wait).await;
            let started = Instant::now();

            if let Some((at, hold)) = change {
                let changer = Arc::clone(&holds);
                tokio::spawn(async move {
                    tokio::time::sleep(at).await;
                    changer.send_replace(hold.map(|hold| Instant::now() + hold));
                });
            }

            sleep_past_holds(holds.subscribe(), secs(5)).await;
            assert_eq!(started.elapsed(), expected, "{label}");
        }
    }

    /// An absurd hold clamps to five minutes, not the rest of the session.
    #[tokio::test(start_paused = true)]
    async fn a_hold_longer_than_the_cap_is_clamped_to_it() {
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::inert(events, sound_tx);

        let before = Instant::now();
        controller.hold_expiry(u64::MAX);
        let held = controller.expiry_hold.borrow().expect("a hold was placed");
        assert_eq!(held, before + Duration::from_secs(MAX_EXPIRY_HOLD_SECS), "u64::MAX seconds is five minutes");

        controller.hold_expiry(0);
        assert_eq!(*controller.expiry_hold.borrow(), None, "0 releases");
    }

    #[tokio::test(start_paused = true)]
    async fn a_spooled_icon_is_deleted_after_the_grace_unless_rewritten_inside_it() {
        crate::capabilities::shm_icons::init_test_spool();
        let grace = ICON_DELETE_GRACE;
        let idle = write_icon_png(9_001, b"idle").unwrap();
        let rewritten = write_icon_png(9_002, b"old").unwrap();
        schedule_icon_deletion(idle.clone());
        schedule_icon_deletion(rewritten.clone());
        tokio::time::advance(grace / 2).await;
        write_icon_png(9_002, b"rewritten in the window").unwrap();
        tokio::time::advance(grace + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(!std::path::Path::new(&idle).exists(), "an untouched icon is deleted after the grace");
        assert!(std::path::Path::new(&rewritten).exists(), "an icon rewritten in the window is in use");
    }

    #[tokio::test]
    async fn the_positional_app_icon_beats_the_image_path_name_which_fills_in_when_it_is_empty() {
        let (events, sound_tx) = test_channels();
        let controller = NotificationsController::inert(events, sound_tx);
        for (positional, expected) in [("firefox", "firefox"), ("", "other")] {
            let hints = Hints { image_path: Some("other".into()), ..Hints::default() };
            controller
                .notify("app".into(), 0, positional.into(), expected.into(), String::new(), vec![], Dict(hints), 0)
                .await;
            let icon =
                controller.snapshot().feed.iter().find(|n| n.summary == expected).and_then(|n| n.app_icon.clone());
            assert_eq!(icon.as_deref(), Some(expected), "positional {positional:?}");
        }
    }

    #[tokio::test]
    async fn sound_is_silenced_by_a_muted_app_dnd_and_quiet() {
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (sound_tx, sound_rx) = std::sync::mpsc::sync_channel(1);
        // Its own root rather than `/usr/share`: the tier sound only has to be a trusted file the
        // registry accepts, and no machine owes the test an installed sound theme.
        let sounds = tempfile::tempdir().unwrap();
        let sound = sounds.path().join("message.oga");
        std::fs::write(&sound, b"").unwrap();
        let mut inert = NotificationsController::inert(events, sound_tx);
        inert.sound_roots = Arc::from([sounds.path().to_path_buf()]);
        let controller = &inert;
        controller.set_sound(Urgency::Normal, sound.to_str().unwrap());
        controller.set_app_muted("vesktop".into(), true);
        let notify = move |app_name: &str, desktop_entry: Option<&'static str>| {
            let hints = Hints { desktop_entry: desktop_entry.map(str::to_string), ..Hints::default() };
            controller.notify(app_name.into(), 0, String::new(), "s".into(), String::new(), vec![], Dict(hints), -1)
        };

        notify("Vesktop", Some("vesktop")).await;
        notify("vesktop", None).await;
        assert!(sound_rx.try_recv().is_err(), "muted by desktop-entry and by app name");
        controller.set_app_muted("vesktop".into(), false);
        notify("vesktop", None).await;
        assert!(sound_rx.try_recv().is_ok(), "unmuting plays the tier sound again");
        controller.set_dnd(true);
        notify("vesktop", None).await;
        assert!(sound_rx.try_recv().is_err(), "DND is silent");
        controller.set_dnd(false);
        controller.set_quiet(true);
        notify("vesktop", None).await;
        assert!(sound_rx.try_recv().is_err(), "quiet is silent");
    }

    #[tokio::test]
    async fn set_sound_with_empty_path_clears_only_that_urgency_tier() {
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (sound_tx, sound_rx) = std::sync::mpsc::sync_channel(1);
        let sounds = tempfile::tempdir().unwrap();
        let sound = sounds.path().join("message.oga");
        let theme = sounds.path().join("sounds/freedesktop/stereo");
        std::fs::create_dir_all(&theme).unwrap();
        std::fs::write(&sound, b"").unwrap();
        std::fs::write(theme.join("bell.oga"), b"").unwrap();

        let mut controller = NotificationsController::inert(events, sound_tx);
        controller.sound_roots = Arc::from([sounds.path().to_path_buf()]);
        let send = dispatcher(shared::Capability::Notifications, super::super::dispatch, &controller);
        let notify = |urgency: u8, sound_name: Option<&str>| {
            let hints =
                Hints { urgency: Some(urgency), sound_name: sound_name.map(str::to_string), ..Hints::default() };
            controller.notify("app".into(), 0, String::new(), "s".into(), String::new(), vec![], Dict(hints), -1)
        };

        send("set_sound", vec![json!("normal"), json!(sound.to_str().unwrap())]);
        send("set_sound", vec![json!("critical"), json!(sound.to_str().unwrap())]);
        notify(1, None).await;
        assert!(sound_rx.try_recv().is_ok(), "registered tier plays");

        // An invalid path leaves the tier registered; `""` clears only the named tier.
        send("set_sound", vec![json!("normal"), json!("/nonexistent/sound.oga")]);
        notify(1, None).await;
        assert!(sound_rx.try_recv().is_ok(), "untrusted path does not clear an existing sound");

        send("set_sound", vec![json!("normal"), json!("")]);
        notify(1, None).await;
        assert!(sound_rx.try_recv().is_err(), "cleared tier plays nothing");
        notify(1, Some("bell")).await;
        assert!(sound_rx.try_recv().is_err(), "sound-name stays silent once the tier is cleared");

        notify(2, None).await;
        assert!(sound_rx.try_recv().is_ok(), "clearing normal leaves critical registered");

        // Clearing an already-empty tier is a no-op, and setting normal again plays again.
        send("set_sound", vec![json!("low"), json!("")]);
        send("set_sound", vec![json!("normal"), json!(sound.to_str().unwrap())]);
        notify(1, None).await;
        assert!(sound_rx.try_recv().is_ok(), "re-registering a cleared tier plays again");
    }

    #[tokio::test]
    async fn resolve_and_spool_image_validates_paths_urls_and_spools_raw_images() {
        crate::capabilities::shm_icons::init_test_spool();
        let trusted = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let trusted_file = trusted.path().join("pic.png");
        let outside_file = outside.path().join("secret.png");
        std::fs::write(&trusted_file, b"ok").unwrap();
        std::fs::write(&outside_file, b"no").unwrap();

        let (events, sound_tx) = test_channels();
        let mut controller = NotificationsController::inert(events, sound_tx);
        controller.trusted_roots = Arc::from([trusted.path().to_path_buf()]);
        let canonical = trusted_file.canonicalize().unwrap().to_string_lossy().into_owned();

        assert_eq!(
            controller.resolve_and_spool_image(9_101, None, Some(trusted_file.display().to_string()), None),
            Some(canonical.clone())
        );
        assert_eq!(
            controller.resolve_and_spool_image(9_102, None, Some(format!("file://{}", trusted_file.display())), None),
            Some(canonical.clone())
        );
        for untrusted in [outside_file.display().to_string(), "/etc/passwd".into(), "file:///etc/passwd".into()] {
            assert_eq!(
                controller.resolve_and_spool_image(9_103, None, Some(untrusted.clone()), None),
                None,
                "{untrusted}"
            );
        }
        assert_eq!(controller.resolve_and_spool_image(9_104, None, None, None), None);

        let from_data = controller
            .resolve_and_spool_image(9_105, Some(valid_rgba_image(2, 2)), None, None)
            .expect("image_data spools");
        assert!(std::path::Path::new(&from_data).exists());
        let from_icon_data = controller
            .resolve_and_spool_image(9_106, None, None, Some(valid_rgba_image(2, 2)))
            .expect("icon_data spools");
        assert!(std::path::Path::new(&from_icon_data).exists());
        assert_eq!(spool_raw_image(9_107, &valid_rgba_image(129, 1)), None, "an out-of-bounds image is dropped");

        let body = format!(r#"hi <img src="{}"/> <img src="/etc/passwd"/>"#, trusted_file.display());
        let hints = Hints { image_path: Some(format!("file://{}", trusted_file.display())), ..Hints::default() };
        controller.notify("app".into(), 0, String::new(), "s".into(), body, vec![], Dict(hints), 0).await;
        let first = &controller.snapshot().feed[0];
        assert_eq!(first.image_path.as_deref(), Some(canonical.as_str()));
        let images: Vec<_> =
            first.body.iter().filter(|span| matches!(span, super::super::NotificationSpan::Image { .. })).collect();
        assert_eq!(images, [&super::super::NotificationSpan::Image { image_path: canonical }], "only the trusted one");
    }
}
