//! `secure_submit` fields: which one is armed, the keystrokes that fill its `SecureBuffer`, and
//! the `SecureSubmit` frame they become without a Lua value holding plaintext (ADR-0005/0027).

use shared::{debug, error};

use super::*;
use crate::layout::secure_submit::sole_secure_submit_in_scope;
use crate::lua::call_logged;

/// `on_cancel` of the reachable focused field. Escape reaches Lua; the secret never does
/// (ADR-0005).
pub(super) fn secure_on_cancel(tree: &layout::ResolvedNode, field: &FocusedField) -> Option<Function> {
    let node = *layout::hit::path_to_node(tree, field.id)?.last()?;
    let Some(node::PaintStyle::TextField { target: Some(found), .. }) = &node.paint else { return None };
    field
        .target
        .matches_declared(found)
        .then(|| node::fields::textfield::on_cancel.read(&node.properties).ok().flatten())
        .flatten()
}

/// A secure submit frame, or `None` for an empty field unless its target takes one. The refusal
/// logs: a dropped submit looks like a lock screen that stopped accepting the password, and nothing
/// downstream can report it. Never log the secret or its length.
fn submit_frame_for(
    generation_id: u32,
    target: &node::SecureSubmitTarget,
    buffer: &mut shared::SecureBuffer,
) -> Option<RendererFrame> {
    // Empty joins an open network (ADR-0029) and starts a greeter login, whose account may have no
    // password; the Supervisor lets it answer only a visible prompt. Anywhere else it is no password,
    // and to lock or polkit it would spend a PAM attempt and the `pam_unix` failure delay.
    use shared::SecureAction as A;
    if buffer.is_empty() && !matches!(target.action, A::NetworkConnect | A::GreeterAuthenticate) {
        debug!(2; "secure submit to {} dropped: the field is empty", target.action);
        return None;
    }
    // Read once with `expose_secret`, then zeroize before the frame leaves this thread (ADR-0005/0027);
    // the socket thread scrubs its copy after its wire write in `crate::socket::pump`.
    let frame = RendererFrame::SecureSubmit(SecureSubmit {
        generation_id,
        target: target.action,
        name: target.name.clone(),
        secret: buffer.expose_secret().to_vec(),
    });
    buffer.zeroize();
    Some(frame)
}

/// The focused `secure_submit` field and the keystrokes typed into it (ADR-0005/0009/0027). The
/// buffer lives inside the focus, so no plaintext can outlive it: dropping zeroizes.
pub(in crate::wayland) struct SecureFocus {
    pub(super) field: FocusedField,
    pub(super) buffer: shared::SecureBuffer,
    /// The field is `masked = false`, so paint may draw `buffer` (see [`follow_mask`]).
    pub(super) revealed: bool,
    /// How much of each `mask_slots` slot shows.
    pub(super) slots: node::SlotLevels,
}

impl SecureFocus {
    pub(super) fn new(field: FocusedField) -> Self {
        Self { field, buffer: shared::SecureBuffer::new(), revealed: false, slots: Default::default() }
    }

    /// Scrubs what was typed and the slots that count it. Dropping does too.
    fn wipe(&mut self) {
        self.buffer.zeroize();
        self.slots.wipe();
    }
}

impl Drop for SecureFocus {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl std::ops::Deref for SecureFocus {
    type Target = FocusedField;
    fn deref(&self) -> &FocusedField {
        &self.field
    }
}

/// [`Focus::secure`]: read anywhere through `Deref`. Nothing outside this file can assign the
/// inner `Option` or reach it mutably, and with no `Default` neither `mem::take` nor
/// `Focus::default()` exists. Replacing the whole slot through `&mut` (`mem::swap`, `mem::replace`
/// with [`SecureSlot::EMPTY`] inside `keyboard`, `app.focus = Focus::new()`) still compiles and moves
/// or drops a live buffer without [`App::focus_secure_submit`]'s upkeep; nothing does that.
pub(in crate::wayland) struct SecureSlot(Option<SecureFocus>);

impl SecureSlot {
    pub(super) const EMPTY: Self = Self(None);
}

impl std::ops::Deref for SecureSlot {
    type Target = Option<SecureFocus>;
    fn deref(&self) -> &Option<SecureFocus> {
        &self.0
    }
}

/// Sole writer of `focus.secure`, for `leave`, capability removal and pointer retarget. A
/// field change replaces the focus and so scrubs, even between nodes sharing a destination;
/// re-arming the same node keeps it (ADR-0050 decision 4).
/// Free for unit-testing without Wayland, as with [`submit_frame_for`].
pub(super) fn retarget_secure_submit(focused: &mut Option<SecureFocus>, next: Option<FocusedField>) {
    if focused.as_deref() != next.as_ref() {
        *focused = next.map(SecureFocus::new);
    }
}

/// Follows the field's `masked`; returns whether that changed. Unmasking scrubs the buffer, so a
/// password typed before an echo-on prompt arrived is never drawn when the prompt unmasks the field.
fn follow_mask(focus: &mut SecureFocus, masked: bool) -> bool {
    if focus.revealed != masked {
        return false;
    }
    if !masked {
        focus.wipe();
    }
    focus.revealed = !masked;
    true
}

/// Reconcile secure focus on keyboard enter from the scoped trees. Empty/untracked scopes and
/// scopes without one `secure_submit` return `None` through [`App::focus_secure_submit`], so moving
/// focus cannot leave keys addressed to the old field. Keep a current field only if still declared
/// in scope, and still reachable there: a prompt that hides while focused is as gone as one a
/// reload deleted. The compositor's `enter` commonly follows a press, so discarding current focus
/// would make a multi-field surface untypable by clicking. Otherwise,
/// [`sole_secure_submit_in_scope`] refuses to guess among several fields; reloads cannot keep
/// deleted targets.
fn focus_on_enter(scope: &[(&str, &layout::ResolvedNode)], current: Option<&FocusedField>) -> Option<FocusedField> {
    let still_declared = |field: &&FocusedField| {
        scope.iter().any(|(id, tree)| {
            *id == field.surface_id
                && super::focus::secure_target_at(tree, field.id)
                    .is_some_and(|target| field.target.matches_declared(target))
        })
    };
    if let Some(current) = current.filter(still_declared) {
        return Some(current.clone());
    }
    let (surface_id, target) = sole_secure_submit_in_scope(scope)?;
    let tree = scope.iter().find(|(id, _)| *id == surface_id)?.1;
    let id = super::focus::secure_id(tree, &target)?;
    Some(FocusedField { surface_id: surface_id.to_string(), id, target })
}

/// Appends `text` to `buffer` up to `max` grapheme clusters in all.
fn push_limited(buffer: &mut shared::SecureBuffer, text: &str, max: Option<usize>) {
    buffer.push_str(super::edit::fit_to_limit(text, max, buffer.grapheme_count()));
}

/// A field is armed only if its surface is in the current key scope and still has a live
/// `wl_surface`: a `keyboard_interactivity = none` panel gets no keys, and a destroyed surface may get
/// no `leave`. Use the same parent-plus-popup `scope` as [`sole_secure_submit_in_scope`], or enter could
/// arm a field the next key prunes.
fn focus_is_still_armed(field: &FocusedField, scope: &[String], its_surface_is_live: bool) -> bool {
    scope.contains(&field.surface_id) && its_surface_is_live
}

impl App {
    /// Every replacement of `focus.secure`, funnelled so [`retarget_secure_submit`] enforces the
    /// buffer's lifetime; [`SecureSlot`] keeps other files from assigning it.
    pub(in crate::wayland) fn focus_secure_submit(&mut self, mut next: Option<FocusedField>) {
        // ponytail: input between a request id change and the frame that shows the new request is
        // bound to the new request. Upgrade: hold such input until the prompt presents it.
        if let Some(field) = &mut next
            && field.target.action.binds_request()
        {
            field.target.name = self.client.request_ids.get(&field.target.action.capability()).cloned();
        }
        if self.focus.secure.as_deref() != next.as_ref() {
            self.repeating = None;
        }
        if next.is_some()
            && let Some(field) = self.focus.text_field.as_mut()
        {
            field.history.clear();
        }
        self.mark_focused_secure_submit_changed();
        if let Some(ref next_field) = next {
            self.mark_field_input_changed(&next_field.surface_id);
            if !self.focus.shown_secure.iter().any(|field| field.is_at(next_field)) {
                self.focus.shown_secure.push(next_field.clone());
            }
            self.focus.held_secure = None;
        }
        retarget_secure_submit(&mut self.focus.secure.0, next);
        self.follow_secure_mask();
        self.invalidate_text_input_focus();
    }

    /// Applies the focused field's current `masked` through [`follow_mask`].
    fn follow_secure_mask(&mut self) {
        let Some(field) = self.focus.secure.as_ref() else {
            return;
        };
        let masked = self
            .client
            .scene()
            .surface(&field.surface_id)
            .is_none_or(|tree| super::focus::secure_field_masked(tree, field.id));
        if let Some(focus) = self.focus.secure.0.as_mut()
            && follow_mask(focus, masked)
        {
            self.mark_focused_secure_submit_changed();
        }
    }

    /// The held field once it is typable, and until then only a field that was not shown `before`, else
    /// [`focus_on_enter`] over scoped trees; called both on `enter` and when trees change under an
    /// existing focus.
    pub(super) fn field_the_scope_declares(
        &self,
        scope: &[String],
        current: Option<&FocusedField>,
        before: &[FocusedField],
    ) -> Option<FocusedField> {
        let trees = self.scoped_trees(scope);
        let Some(held) = &self.focus.held_secure else { return focus_on_enter(&trees, current) };
        if let Some(target) = self.typable_target(held) {
            return Some(FocusedField { target: target.clone(), ..held.clone() });
        }
        focus_on_enter(&trees, None).filter(|field| !before.iter().any(|shown| shown.is_at(field)))
    }

    /// What the node of `field` submits to now; `None` while it is disabled.
    fn typable_target(&self, field: &FocusedField) -> Option<&node::SecureSubmitTarget> {
        super::focus::secure_target_at(self.client.scene().surface(&field.surface_id)?, field.id)
    }

    /// The `secure_submit` fields shown on the live surfaces of `scope`, disabled ones too.
    pub(super) fn shown_secure_fields(&self, scope: &[String]) -> Vec<FocusedField> {
        let mut found = Vec::new();
        for (surface_id, tree) in self.scoped_trees(scope).into_iter().filter(|(id, _)| self.surface_is_live(id)) {
            let mut stack = vec![tree];
            while let Some(node) = stack.pop() {
                if !node.visible || node.leaving {
                    continue;
                }
                if let Some(node::PaintStyle::TextField { target: Some(target), .. }) = &node.paint {
                    found.push(FocusedField { surface_id: surface_id.to_owned(), id: node.id, target: target.clone() });
                }
                stack.extend(node.content_children().rev());
            }
        }
        found
    }

    /// Keeps the hold on its field while that is among `shown`, else moves it to the first one there for the
    /// same request, else ends it. `network`/`connect` and `lock` targets have no name to tell two requests
    /// apart, so a typable field counts only if the held one is gone from `scope`: one merely hidden there is
    /// another row's. Returns whether it ended.
    pub(super) fn follow_held_secure(&mut self, scope: &[String], shown: &[FocusedField]) -> bool {
        let Some(held) = self.focus.held_secure.take() else { return false };
        let same_node = |field: &&FocusedField| (&field.surface_id, field.id) == (&held.surface_id, held.id);
        self.focus.held_secure = if shown.iter().any(|field| same_node(&field)) {
            Some(held)
        } else {
            let hidden = self
                .scoped_trees(scope)
                .iter()
                .any(|(id, tree)| *id == held.surface_id && layout::hit::contains_node(tree, held.id));
            let mut same = shown.iter().filter(|field| held.target.matches_declared(&field.target));
            same.find(|field| !hidden || self.typable_target(field).is_none())
                .map(|field| FocusedField { target: held.target.clone(), ..field.clone() })
        };
        let ended = self.focus.held_secure.is_none();
        if ended {
            // A key pressed for this field must not repeat into another one or `on_key`.
            self.repeating = None;
        }
        ended
    }

    /// Whether the held field, or the one it was rebuilt as, is still disabled for its check on some surface.
    /// Without the keyboard here nothing ends a hold before the next `enter`.
    pub(in crate::wayland::input) fn held_secure_is_checked(&self) -> bool {
        let everywhere: Vec<String> = self.surfaces.iter().map(|tracked| tracked.surface_id.clone()).collect();
        self.focus.held_secure.as_ref().is_some_and(|held| {
            self.shown_secure_fields(&everywhere)
                .iter()
                .any(|field| held.target.matches_declared(&field.target) && self.typable_target(field).is_none())
        })
    }

    /// Arm a newly visible sole `secure_submit` when the tree changes under existing focus. Enter
    /// alone misses the network prompt: the bar receives its one `enter` when the panel opens, then
    /// a click sets `network.password_ssid` and reveals the field without moving focus. Changing
    /// layer `keyboard_interactivity` instead breaks the popup grab; niri dismissed that popup in
    /// the same frame the field armed. Only arm when empty; [`sole_secure_submit_in_scope`] refuses
    /// to guess among several fields (ADR-0050 decision 4), and one already
    /// shown takes the keys from no control.
    pub(in crate::wayland) fn arm_secure_focus_if_the_scope_now_declares_one(&mut self, scope: &[String]) {
        if self.focus.secure.is_some() || self.focus.keyboard.is_none() {
            return;
        }
        let shown = self.shown_secure_fields(scope);
        if self.follow_held_secure(scope, &shown) {
            self.restore_typing_control_on_enter(scope);
        }
        let before = std::mem::replace(&mut self.focus.shown_secure, shown);
        let Some(field) = self.field_the_scope_declares(scope, None, &before) else {
            return;
        };
        // Armed when it was disarmed, a held field only gets back what it had, even as another node.
        let held = self
            .focus
            .held_secure
            .as_ref()
            .is_some_and(|held| (&held.surface_id, held.id) == (&field.surface_id, field.id));
        let seen = held || before.iter().any(|shown| shown.is_at(&field));
        if seen
            && !held
            && self.focus.control.as_ref().is_some_and(|control| control.kind != super::focus::ControlKind::Masked)
        {
            return;
        }
        // Destroyed surfaces may retain `focus.keyboard` without a `leave`; arming would scrub and
        // re-arm on every pass.
        if !self.surface_is_live(&field.surface_id) {
            return;
        }
        debug!(
            "{}'s `secure_submit` field ({}) became typable under the keyboard focus already held",
            field.surface_id, field.target.action
        );
        self.focus_secure_submit(Some(field));
        if !seen {
            self.move_control_to_secure();
        }
    }

    /// Moves control focus off the button or plain field that held it when the secure field armed
    /// unasked, or neither would take the keys.
    pub(super) fn move_control_to_secure(&mut self) {
        if let Some(field) = self.focus.secure.as_deref().filter(|_| self.focus.control.is_some()) {
            let (surface_id, id) = (field.surface_id.clone(), field.id);
            self.set_control_focus(Some(FocusedControl { surface_id, id, kind: super::focus::ControlKind::Masked }));
        }
    }

    /// Disarms a field that is hidden or gone; the plain field it covered goes on typing.
    fn drop_gone_secure(&mut self) {
        self.focus_secure_submit(None);
        self.restore_typing_control_on_enter(&self.keyboard_focus_scope());
    }

    /// Drop stale secure focus and scrub its half-typed secret before every keystroke; all
    /// transitions use [`App::focus_secure_submit`], even when no `leave` followed.
    pub(in crate::wayland::input) fn prune_secure_focus(&mut self) {
        let Some(field) = self.focus.secure.as_ref() else {
            return;
        };
        if focus_is_still_armed(field, &self.keyboard_focus_scope(), self.surface_is_live(&field.surface_id)) {
            return;
        }
        debug!(
            2; "the focused secure_submit field is no longer the one receiving keys; dropping it and scrubbing its buffer"
        );
        self.drop_gone_secure();
    }

    pub(in crate::wayland) fn prune_secure_focus_after_resolve(&mut self) {
        if let Some(field) = self.focus.secure.as_deref() {
            let declared = self
                .client
                .scene()
                .surface(&field.surface_id)
                .and_then(|tree| super::focus::secure_target_at(tree, field.id));
            if !declared.is_some_and(|target| field.target.matches_declared(target)) {
                let armed = field.clone();
                let scope = self.keyboard_focus_scope();
                self.focus.held_secure = Some(armed.clone());
                self.follow_held_secure(&scope, &self.shown_secure_fields(&scope));
                // Another field that is typable already means the armed one hid or was replaced, not that its
                // answer is being checked.
                let replaced = |held: &FocusedField| held.id != armed.id && self.typable_target(held).is_some();
                if self.focus.held_secure.as_ref().is_none_or(replaced) {
                    self.focus.held_secure = None;
                    self.drop_gone_secure();
                } else {
                    self.focus_secure_submit(None);
                }
            } else if field.target.action.binds_request()
                && field.target.name.as_ref() != self.client.request_ids.get(&field.target.action.capability())
            {
                self.focus_secure_submit(Some(field.clone()));
            }
        }
        self.follow_secure_mask();
    }

    /// Poll-turn cleanup for a destroyed surface. Only liveness is checked here: checking routing
    /// would disarm a multi-field press before its matching `enter`, which `sole_secure_submit`
    /// cannot re-choose. This bounds plaintext residency when lock teardown gets no `leave`.
    pub(in crate::wayland) fn drop_secure_focus_if_its_surface_is_gone(&mut self) {
        let gone = self.focus.secure.as_ref().is_some_and(|field| !self.surface_is_live(&field.surface_id));
        if gone {
            debug!(2; "the surface holding the focused secure_submit field is gone; dropping it and scrubbing its buffer");
            self.drop_gone_secure();
            // No `leave` follows either, so no press held there may be released into what is left
            // (`focus_secure_submit` clears `repeating`). Not `keyboard_lost`: the keyboard may stay
            // on a parent, with its modifiers still held.
            self.pressed_keys.clear();
        }
    }

    /// The masked field on `surface_id` that takes the keys.
    pub(in crate::wayland) fn masked_field(&self, surface_id: &str) -> Option<layout::NodeId> {
        self.focus.secure.as_ref().filter(|f| f.field.surface_id == surface_id && !f.revealed).map(|f| f.field.id)
    }

    /// Moves the `mask_slots` of the focused field on `surface_id` toward what is typed. Returns whether
    /// one is still fading, which only paint may act on.
    pub(in crate::wayland) fn step_mask_slots(&mut self, surface_id: &str, now: std::time::Instant) -> bool {
        let Some(focus) = self.focus.secure.0.as_mut().filter(|f| f.field.surface_id == surface_id && !f.revealed)
        else {
            return false;
        };
        let tree = self.client.scene().surface(surface_id);
        let field = tree.and_then(|tree| layout::hit::path_to_node(tree, focus.field.id)?.last().copied());
        let Some(node::PaintStyle::TextField { slots: Some(style), .. }) = field.and_then(|field| field.paint.as_ref())
        else {
            return false;
        };
        focus.slots.step(focus.buffer.grapheme_count(), style, now)
    }

    /// Appends typed or pasted text, cut to the focused field's `max_length`.
    pub(in crate::wayland) fn push_secure_text(&mut self, text: &str) {
        let max = self.focus.secure.as_ref().and_then(|f| self.field_max_length(&f.surface_id, f.id));
        if let Some(focus) = self.focus.secure.0.as_mut() {
            push_limited(&mut focus.buffer, text, max);
        }
    }

    /// Apply one secure key (ADR-0005). Focus is the destination gate; masked fields without one
    /// are never focused. Bytes go `KeyEvent` → native `SecureBuffer` → Supervisor, never Lua.
    pub(super) fn apply_secure_key(&mut self, event: &KeyEvent, repeat: bool) {
        let action = key_action(event, repeat, self.held.ctrl, self.held.shift);
        if !super::focus::secure_key_reaches_field(
            self.focus.control.as_ref(),
            self.focus.secure.as_deref(),
            matches!(action, KeyAction::Clear),
        ) {
            // Enter with nothing focused is the shape a stuck lock screen takes: the keys went
            // nowhere, `finish_secure_submit` is never reached, and every refusal log lives below
            // this return. Only the submit key says so, or an unfocused keyboard would log per
            // keystroke.
            //
            // A plain field taking keys is not that shape: both focuses see every key, so Enter in
            // a notification reply or a search box arrives here with an `on_submit` waiting for it.
            if matches!(action, KeyAction::Submit)
                && !self.focus.text_field.as_ref().is_some_and(|field| self.text_field_takes_keys(field))
            {
                debug!(
                    2; "submit pressed while no secure field holds focus; nothing was typed into one and nothing was sent"
                );
            }
            return;
        }
        // Append/backspace/clear all change the drawn character count.
        self.mark_focused_secure_submit_changed();
        match action {
            KeyAction::Append(text) => self.push_secure_text(text),
            // `pop_grapheme` zeroizes dropped bytes, not just the length. Only the backwards one:
            // every other reach needs a caret, and a secret holds none (ADR-0064).
            KeyAction::Erase(Motion::Left) => {
                if let Some(focus) = self.focus.secure.0.as_mut() {
                    focus.buffer.pop_grapheme();
                }
            }
            KeyAction::Erase(_) => {}
            // Scrub through the transition seam, then re-arm: `on_cancel` may keep the prompt open.
            KeyAction::Clear => {
                let cleared = self.focus.secure.as_ref().is_some_and(|f| !f.buffer.is_empty());
                let field = self.focus.secure.as_deref().cloned();
                self.focus_secure_submit(None);
                self.focus_secure_submit(field.clone());
                if let Some(field) = field
                    && let Some(on_cancel) =
                        self.client.scene().surface(&field.surface_id).and_then(|tree| secure_on_cancel(tree, &field))
                {
                    crate::lua::focus::begin_callback(self.client.lua(), &field.surface_id, true);
                    call_logged(&on_cancel, cleared, format_args!("{}: on_cancel", field.surface_id));
                    crate::lua::focus::end_callback(self.client.lua());
                }
            }
            KeyAction::Submit => self.finish_secure_submit(),
            // Password prompts have no navigation, and a masked field has no caret to move: a
            // position in a secret is a position the tree must never hold (ADR-0064).
            KeyAction::Move(_) | KeyAction::SelectAll | KeyAction::Undo | KeyAction::Redo | KeyAction::Ignore => {}
        }
    }

    /// Build and queue a completed `secure_submit`; the buffer is scrubbed whether or not
    /// [`submit_frame_for`] refuses it.
    pub(in crate::wayland::input) fn finish_secure_submit(&mut self) {
        // The log must separate "the password went nowhere" from "you submitted an empty field".
        let Some(focus) = self.focus.secure.0.as_mut() else {
            debug!(
                2; "secure_submit dropped: no focused textfield named a capability and action to address it to, so nothing was sent"
            );
            return;
        };
        let target = focus.field.target.clone();
        let frame = submit_frame_for(self.generation_id, &target, &mut focus.buffer);
        focus.wipe();
        let Some(frame) = frame else {
            debug!(2; "secure_submit to {} dropped: nothing had been typed", target.action);
            return;
        };
        if let Err(e) = self.outbound_tx.send(frame) {
            error!("failed to queue SecureSubmit for the socket thread: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{field, key, secure_submit_table, target, textfield, tree_with};
    use super::*;

    fn typed_into(field: FocusedField, text: &str) -> Option<SecureFocus> {
        let mut focus = SecureFocus::new(field);
        focus.buffer.push_str(text);
        Some(focus)
    }

    /// The frame takes the secret and scrubs what it copied, without relying on the focus's own wipe.
    #[test]
    fn a_submit_frame_empties_the_buffer_it_read() {
        let mut buffer = shared::SecureBuffer::new();
        buffer.push_str("private");
        let target = node::SecureSubmitTarget { action: shared::SecureAction::SecretsStore, name: Some("mail".into()) };
        let Some(RendererFrame::SecureSubmit(submit)) = submit_frame_for(5, &target, &mut buffer) else {
            unreachable!()
        };
        assert!(buffer.is_empty());
        assert_eq!((submit.name.as_deref(), submit.secret.as_slice()), (Some("mail"), b"private".as_slice()));
    }

    /// A password typed under the mask before an echo-on prompt arrived must not be drawn when that
    /// prompt unmasks the field; text typed while unmasked survives masking again.
    #[test]
    fn unmasking_scrubs_what_was_typed_under_the_mask() {
        let mut focus = typed_into(field("screen@TEST", "lock", "authenticate"), "hunter2").unwrap();
        assert!(!follow_mask(&mut focus, true), "a masked field stays as it was");
        assert_eq!(focus.buffer.expose_secret(), b"hunter2");
        assert!(follow_mask(&mut focus, false));
        assert!(focus.revealed && focus.buffer.is_empty());
        focus.buffer.push_str("123456");
        assert!(!follow_mask(&mut focus, false), "staying unmasked keeps the code being typed");
        assert!(follow_mask(&mut focus, true));
        assert!(!focus.revealed);
        assert_eq!(focus.buffer.expose_secret(), b"123456");
    }

    /// A password typed for one field must not be submitted by the next. The surface is part of the
    /// identity because a lock screen on each of two monitors declares the same destination.
    /// `shared/tests/secure_buffer_drop_zeroizes.rs` guarantees the dropped buffer is scrubbed.
    #[test]
    fn retargeting_secure_submit_scrubs_unless_it_re_arms_the_same_field() {
        let lock = |surface| field(surface, "lock", "authenticate");
        for (next, kept, why) in [
            (
                Some(field("bar@DP-1", "network", "connect")),
                Some(&b""[..]),
                "a password typed for one destination must not reach the next one's capability",
            ),
            (Some(lock("screen@eDP-1")), Some(b""), "a field is its surface as well as its destination"),
            (None, None, "focus leaving with no submit must drop what it accumulated"),
            (
                Some(lock("screen@DP-1")),
                Some(b"hunter2"),
                "re-focusing the same field must not eat the entry in progress",
            ),
        ] {
            let mut focused = typed_into(lock("screen@DP-1"), "hunter2");
            retarget_secure_submit(&mut focused, next.clone());
            assert_eq!(focused.as_deref(), next.as_ref(), "{why}");
            assert_eq!(focused.as_ref().map(|focus| focus.buffer.expose_secret()), kept, "{why}");
        }
    }

    #[test]
    fn keyboard_focus_arriving_on_nothing_typable_disarms_whatever_was_armed() {
        // Both of `KeyboardHandler::enter`'s "nothing to arm" cases, once early returns that left
        // the previous surface's field armed while keystrokes kept accumulating into it. `enter`
        // now pushes this answer through `App::focus_secure_submit` whatever it is.
        let lua = Lua::new();
        let untypable = tree_with(&lua, vec![textfield(&lua, None)]);
        let armed = field("screen@TEST", "lock", "authenticate");
        assert_eq!(focus_on_enter(&[], Some(&armed)), None, "an `enter` on a surface this process already destroyed");
        assert_eq!(
            focus_on_enter(&[("bar@TEST", &untypable)], Some(&armed)),
            None,
            "a surface whose tree names no destination"
        );

        let typable = tree_with(&lua, vec![textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")))]);
        let mut auto_armed = armed.clone();
        auto_armed.id = super::focus::secure_id(&typable, &auto_armed.target).unwrap();
        assert_eq!(focus_on_enter(&[("screen@TEST", &typable)], None), Some(auto_armed));

        // What an `enter` must *not* undo: a press on a surface declaring two fields picked one the
        // sole-field rule refuses to pick, and the compositor's `enter` for that surface commonly
        // follows the press that caused it.
        let two_fields = tree_with(
            &lua,
            vec![
                textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate"))),
                textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate"))),
            ],
        );
        let mut pressed = field("screen@TEST", "polkit", "authenticate");
        pressed.id = super::focus::secure_id(&two_fields, &pressed.target).unwrap();
        assert_eq!(focus_on_enter(&[("screen@TEST", &two_fields)], Some(&pressed)), Some(pressed));
        assert_eq!(
            focus_on_enter(&[("screen@TEST", &two_fields)], Some(&field("bar@TEST", "network", "connect"))),
            None,
            "a field belonging to no surface in scope is not this scope's to keep"
        );
    }

    #[test]
    fn keyboard_focus_on_a_panel_takes_the_field_on_the_popup_shown_under_it() {
        // A config raises the parent's `keyboard_interactivity` from a click inside a popup that is
        // already open, and niri only hands a popup the keyboard if its parent held it when the
        // popup mapped. So the keys arrive on the parent while the only field in reach is on the
        // popup. Scoped to the entering surface alone this armed nothing.
        let lua = Lua::new();
        let bar = tree_with(&lua, vec![]);
        let panel = tree_with(&lua, vec![textfield(&lua, Some(secure_submit_table(&lua, "network", "connect")))]);

        assert_eq!(
            focus_on_enter(&[("bar@TEST", &bar), ("panel@TEST", &panel)], None),
            Some(FocusedField {
                id: super::focus::secure_id(&panel, &target("network", "connect")).unwrap(),
                ..field("panel@TEST", "network", "connect")
            }),
            "the field is armed on the surface that declares it, not on the one holding the keyboard"
        );

        // And the sole-field rule still spans the whole scope rather than each tree separately:
        // one field on the bar and one on its popup is still two destinations to guess between.
        let typable_bar =
            tree_with(&lua, vec![textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")))]);
        assert_eq!(focus_on_enter(&[("bar@TEST", &typable_bar), ("panel@TEST", &panel)], None), None);
    }

    #[test]
    fn a_field_is_armed_only_while_its_own_surface_holds_the_keyboard_and_still_exists() {
        // One per-keystroke question replaces clearing calls at five or six teardown sites. The
        // liveness half is the traced leak: type a login password on the lock screen, the
        // compositor sends `finished`, `teardown_lock_surfaces` destroys the `wl_surface` with no
        // `leave` required to follow, so the plaintext would stay live in `SecureFocus::buffer`.
        let armed = field("screen@TEST", "lock", "authenticate");
        let scope = |ids: &[&str]| ids.iter().map(|id| (*id).to_string()).collect::<Vec<_>>();
        assert!(focus_is_still_armed(&armed, &scope(&["screen@TEST"]), true));
        assert!(
            !focus_is_still_armed(&armed, &scope(&["screen@TEST"]), false),
            "its `wl_surface` is gone, whether or not a `leave` ever came"
        );
        assert!(!focus_is_still_armed(&armed, &scope(&["bar@TEST"]), true), "another surface is receiving the keys");
        assert!(!focus_is_still_armed(&armed, &[], true), "the keyboard is on a surface this process does not own");
        // The half `keyboard_focus_scope` buys: the keyboard sits on the bar, the field is on the
        // popup shown under it, and a keystroke reaches it. Without this clause every key pruned
        // the focus `enter` had just armed.
        let on_popup = field("panel@TEST", "network", "connect");
        assert!(focus_is_still_armed(&on_popup, &scope(&["bar@TEST", "panel@TEST"]), true));
        assert!(!focus_is_still_armed(&on_popup, &scope(&["bar@TEST"]), true), "the popup is no longer shown");
    }

    impl SecureFocus {
        /// What was typed, for tests outside this module.
        pub(in crate::wayland) fn typed(&self) -> &shared::SecureBuffer {
            &self.buffer
        }
    }

    fn key_a(raw_code: u32) -> KeyEvent {
        KeyEvent { raw_code, ..key(Keysym::a, Some("a")) }
    }

    /// One panel, `prompt`, holding `child`, with `on_key` logging into `log`; the keyboard on it.
    fn prompt_app(child: &str) -> (App, tempfile::TempDir) {
        let (mut app, dir) = App::test_app(&format!(
            r#"
            log = {{}}
            masked = state("masked", true)
            return panel {{
                id = "prompt",
                layer = "top",
                output = "active",
                width = 200,
                height = 80,
                on_key = function(k) log[#log + 1] = k.name; return true end,
                child = {child},
            }}
            "#
        ));
        app.focus.keyboard = Some("prompt".to_string());
        (app, dir)
    }

    fn arm(app: &mut App) {
        let scope = app.keyboard_focus_scope();
        app.arm_secure_focus_if_the_scope_now_declares_one(&scope);
        assert!(app.focus.secure.is_some());
    }

    /// The turn's end samples whether to search after it drops a dead surface's secure field, so
    /// the same turn searches.
    #[test]
    fn the_turn_end_searches_once_a_dead_surfaces_secure_field_is_dropped() {
        use crate::wayland::main_loop::settle_focus_after_turn;
        let (mut app, _dir) =
            prompt_app(r#"textfield { secure_submit = { capability = "lock", action = "authenticate" } }"#);
        arm(&mut app);
        assert!(!settle_focus_after_turn(&mut app), "a live secure field holds the keys");
        assert!(app.focus.secure.is_some());
        // Torn down under a keyboard that stays on another surface, so no `leave` clears the field.
        app.focus.keyboard = Some("bar".into());
        app.drop_role_object(0);
        assert!(app.focus.secure.is_some());
        assert!(settle_focus_after_turn(&mut app));
        assert!(app.focus.secure.is_none());
    }

    fn press(app: &mut App, keysym: Keysym, utf8: &str) {
        app.apply_key(&key(keysym, Some(utf8)), false, Some(1));
    }

    fn push_request(app: &mut App, capability: &str, request_id: &str) {
        use crate::client::FrameOutcome;

        let frame = shared::SupervisorFrame::StateSnapshot(shared::StateSnapshot {
            capability: capability.into(),
            revision: 0,
            payload: serde_json::json!({ "request_id": request_id }),
        });
        assert_eq!(app.client.handle_frame(frame), FrameOutcome::SecureRequestChanged);
        app.prune_secure_focus_after_resolve();
    }

    #[test]
    fn enter_sends_the_typed_bytes_to_the_supervisor_once_and_none_to_lua() {
        let (mut app, _dir) =
            prompt_app(r#"textfield { secure_submit = { capability = "polkit", action = "authenticate" } }"#);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.outbound_tx = tx;
        app.generation_id = 9;
        push_request(&mut app, "polkit", "1");
        arm(&mut app);
        for text in ["p", "w", "x"] {
            press(&mut app, Keysym::a, text);
        }
        press(&mut app, Keysym::BackSpace, "\u{8}");
        press(&mut app, Keysym::Return, "\r");

        let Ok(RendererFrame::SecureSubmit(submit)) = rx.try_recv() else { panic!("Enter queued no SecureSubmit") };
        assert_eq!(
            (submit.generation_id, submit.target, submit.name.as_deref()),
            (9, shared::SecureAction::PolkitAuthenticate, Some("1"))
        );
        assert!(submit.secret == b"pw", "the frame must carry exactly what was typed, less the erased key");
        assert!(app.focus.secure.as_ref().is_some_and(|f| f.buffer.is_empty()), "armed and scrubbed");
        press(&mut app, Keysym::Return, "\r");
        assert!(rx.try_recv().is_err(), "an Enter on the emptied field sends nothing");
        assert!(app.lua_log().is_empty(), "no key of a secure field reaches on_key");
    }

    #[test]
    fn a_new_request_scrubs_and_rearms_a_static_field_without_layout() {
        for capability in ["polkit", "greeter"] {
            let (mut app, _dir) = prompt_app(&format!(
                r#"textfield {{ secure_submit = {{ capability = "{capability}", action = "authenticate" }} }}"#
            ));
            while app.client.re_resolve_if_dirty() {}
            push_request(&mut app, capability, "1");
            arm(&mut app);
            for (id, expected) in [("2", Some("2")), ("", None)] {
                press(&mut app, Keysym::a, "a");
                assert!(!app.focus.secure.as_ref().unwrap().buffer.is_empty());
                push_request(&mut app, capability, id);
                assert!(!app.client.re_resolve_if_dirty());
                let focus = app.focus.secure.as_ref().unwrap();
                assert!(focus.buffer.is_empty());
                assert_eq!(focus.target.name.as_deref(), expected);
            }
        }
    }

    /// A passwordless account logs in on Enter alone; an empty field sends the lock nothing.
    #[test]
    fn only_a_target_that_takes_an_empty_answer_gets_one() {
        for (capability, sent) in [("greeter", true), ("lock", false)] {
            let target = target(capability, "authenticate");
            assert_eq!(submit_frame_for(1, &target, &mut shared::SecureBuffer::new()).is_some(), sent, "{capability}");
        }
    }

    #[test]
    fn escape_scrubs_the_field_keeps_it_armed_and_tells_on_cancel_whether_it_held_text() {
        let (mut app, _dir) = prompt_app(
            r#"textfield {
                secure_submit = { capability = "lock", action = "authenticate" },
                on_cancel = function(cleared) log[#log + 1] = "cancel:" .. tostring(cleared) end,
            }"#,
        );
        arm(&mut app);
        press(&mut app, Keysym::a, "a");
        press(&mut app, Keysym::Escape, "\u{1b}");
        assert!(app.focus.secure.as_ref().is_some_and(|f| f.buffer.is_empty()), "armed and scrubbed");
        press(&mut app, Keysym::Escape, "\u{1b}");
        assert_eq!(app.lua_log(), ["cancel:true", "cancel:false"]);
    }

    #[test]
    fn the_fields_masked_is_followed_on_arming_and_on_every_resolve() {
        let (mut app, _dir) = prompt_app(
            r#"textfield { masked = masked, secure_submit = { capability = "lock", action = "authenticate" } }"#,
        );
        arm(&mut app);
        press(&mut app, Keysym::a, "a");
        let revealed = |app: &App| app.focus.secure.as_ref().unwrap().revealed;
        assert!(!revealed(&app));

        app.client.lua().load("masked:set(false)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        let edits = app.field_edits;
        app.prune_secure_focus_after_resolve();
        assert!(revealed(&app));
        assert_ne!(app.field_edits, edits, "the field repaints without its mask");

        app.focus_secure_submit(None);
        arm(&mut app);
        assert!(revealed(&app), "arming an unmasked field reveals it");
        press(&mut app, Keysym::a, "b");
        app.client.lua().load("masked:set(true)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.prune_secure_focus_after_resolve();
        assert!(!revealed(&app));
    }

    #[test]
    fn removing_a_secure_fields_node_on_a_live_surface_stops_key_repeat() {
        let (mut app, _dir) = App::test_app(
            r#"
            log = {}
            show = state("show", true)
            return panel {
                id = "prompt",
                layer = "top",
                output = "active",
                width = 200,
                height = 80,
                on_key = function(k) log[#log + 1] = "press:" .. k.name; return true end,
                on_key_release = function(k) log[#log + 1] = "release:" .. k.name end,
                child = row {
                    children = computed({show}, function(open)
                        if open then
                            return { textfield { secure_submit = { capability = "lock", action = "authenticate" } } }
                        end
                        return {}
                    end)
                }
            }
            "#,
        );

        app.focus.keyboard = Some("prompt".to_string());
        app.repeat_info = Some((std::time::Duration::ZERO, std::time::Duration::ZERO));
        arm(&mut app);

        let event = key_a(30);
        app.apply_key(&event, false, Some(1));
        app.arm_repeat(event.clone());
        assert!(app.repeating.is_some());
        app.fire_due_repeat();
        assert_eq!(app.focus.secure.as_ref().unwrap().buffer.expose_secret(), b"aa");
        assert!(app.lua_log().is_empty(), "an armed secure field silences on_key");

        // Remove the secure_submit node while keeping the panel surface alive.
        app.client.lua().load("show:set(false)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.prune_secure_focus_after_resolve();

        assert!(app.surface_is_live("prompt"), "the surface stayed alive");
        assert!(app.focus.secure.is_none());
        assert!(app.repeating.is_none(), "dropping secure focus must stop the held key repeat");

        app.fire_due_repeat();
        app.release_offered_key(event.raw_code);
        assert!(
            app.lua_log().is_empty(),
            "neither a repeat nor a synthetic release may reach the surface after the field goes"
        );
    }

    #[test]
    fn pruning_stale_secure_focus_on_a_repeat_drops_the_repeat_instead_of_leaking_it() {
        let (mut app, _dir) = App::test_app(
            r#"
            log = {}
            return {
                panel {
                    id = "prompt",
                    layer = "top",
                    output = "active",
                    width = 200,
                    height = 80,
                    child = textfield { secure_submit = { capability = "lock", action = "authenticate" } },
                },
                panel {
                    id = "other",
                    layer = "top",
                    output = "active",
                    width = 200,
                    height = 80,
                    on_key = function(k) log[#log + 1] = k.name .. ":" .. tostring(k["repeat"]); return true end,
                },
            }
            "#,
        );

        app.focus.keyboard = Some("prompt".to_string());
        app.repeat_info = Some((std::time::Duration::ZERO, std::time::Duration::ZERO));
        arm(&mut app);

        let event = key_a(30);
        app.apply_key(&event, false, Some(1));
        app.arm_repeat(event.clone());
        assert!(app.repeating.is_some());

        // Focus moves before a resolve prune (e.g. scope changed before next turn's repeat fires).
        app.focus.keyboard = Some("other".to_string());
        app.fire_due_repeat();

        assert!(app.focus.secure.is_none());
        assert!(app.repeating.is_none());
        assert!(app.lua_log().is_empty(), "the held repeat must not leak into the newly focused surface");

        // A fresh press while secure focus is stale prunes secure focus and reaches the new surface.
        app.focus.keyboard = Some("prompt".to_string());
        arm(&mut app);
        app.focus.keyboard = Some("other".to_string());
        app.apply_key(&event, false, Some(2));
        assert!(app.focus.secure.is_none());
        assert_eq!(app.lua_log(), ["a:false"]);
    }

    #[test]
    fn focus_secure_submit_clears_repeat_only_when_the_secure_target_changes() {
        let (mut app, _dir) = prompt_app(
            r#"column {
                children = {
                    textfield { secure_submit = { capability = "lock", action = "authenticate" } },
                    textfield { secure_submit = { capability = "polkit", action = "authenticate" } },
                },
            }"#,
        );
        app.repeat_info = Some((std::time::Duration::ZERO, std::time::Duration::from_secs(60)));

        // Plain/on_key repeat survives `focus_secure_submit(None)` when no secure field was armed.
        let event = key_a(30);
        app.apply_key(&event, false, Some(1));
        app.arm_repeat(event.clone());
        app.focus_secure_submit(None);
        assert!(app.repeating.is_some(), "None -> None must not cancel an unrelated repeat");
        app.fire_due_repeat();
        app.fire_due_repeat();
        assert_eq!(app.lua_log(), ["a", "a"]);

        // Re-focusing the same secure field preserves repeat; switching to another clears it.
        let tree = app.client.scene().surface("prompt").unwrap();
        let lock_id = super::focus::secure_id(tree, &target("lock", "authenticate")).unwrap();
        let polkit_id = super::focus::secure_id(tree, &target("polkit", "authenticate")).unwrap();
        let lock_field =
            FocusedField { surface_id: "prompt".into(), id: lock_id, target: target("lock", "authenticate") };
        let polkit_field =
            FocusedField { surface_id: "prompt".into(), id: polkit_id, target: target("polkit", "authenticate") };

        app.focus_secure_submit(Some(lock_field.clone()));
        app.apply_key(&event, false, Some(2));
        app.arm_repeat(event.clone());
        app.focus_secure_submit(Some(lock_field));
        assert!(app.repeating.is_some(), "re-focusing the same field keeps the repeat");

        app.focus_secure_submit(Some(polkit_field));
        assert!(app.repeating.is_none(), "switching to a different secure field clears the repeat");
        app.fire_due_repeat();
        assert!(app.focus.secure.as_ref().unwrap().buffer.is_empty());

        // `drop_secure_focus_if_its_surface_is_gone` still clears repeat via `focus_secure_submit(None)`.
        app.apply_key(&event, false, Some(3));
        app.arm_repeat(event);
        assert!(app.repeating.is_some());
        app.focus.keyboard = None;
        app.drop_role_object(0);
        assert!(!app.surface_is_live("prompt"));
        app.drop_secure_focus_if_its_surface_is_gone();
        assert!(app.focus.secure.is_none());
        assert!(app.repeating.is_none());
    }

    use crate::layout::paint::{DisplayList, build_with_control};
    use crate::layout::scene::ResolvedNode;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    /// A field of 4 slots whose every signal a config could bind is bound, and whose looping cursor
    /// holds, jumps and tweens.
    const SLOTS: &str = r##"textfield {
        id = "field", width = 200, height = 40, masked = masked,
        geometry = geometry("field"), settled = settled("field"), focused = focused("field"),
        secure_submit = { capability = "lock", action = "authenticate" },
        mask_slots = {
            max = 4, fade = FADE,
            empty = function(i) runs = (runs or 0) + 1; return rect { width = 20, height = 20, background = "#111111" } end,
            filled = function(i) runs = runs + 1; return text { content = "*" .. i } end,
            cursor = function(i)
                runs = runs + 1
                return rect { width = 8, height = 8, background = "#ff0000", animate = { opacity = { duration = 100,
                    keyframes = { 1, 1, 0.2, { value = 1, duration = 0 } },
                    loops = "infinite",
                } } }
            end,
        },
    }"##;

    fn slots_app(fade: &str) -> (App, tempfile::TempDir) {
        let (mut app, dir) = prompt_app(&SLOTS.replace("FADE", fade));
        arm(&mut app);
        while app.client.re_resolve_if_dirty() {}
        (app, dir)
    }

    /// The prompt as the next frame would paint it at `now`, and whether a fade wants another.
    fn painted(app: &mut App, now: Instant) -> (DisplayList, bool) {
        let fading = app.step_mask_slots("prompt", now);
        let focus: Vec<_> = app.field_focus_for("prompt").into_iter().collect();
        let tree = app.client.scene().surface("prompt").unwrap();
        (build_with_control(tree, 1.0, &focus, None, &app.shaping), fading)
    }

    /// The text painted at `now` with its opacity, and whether the red cursor is over slot `n`.
    fn shows(app: &mut App, now: Instant) -> (Vec<(String, f32)>, Option<usize>) {
        use crate::layout::paint::Draw;
        let (list, _) = painted(app, now);
        let (mut text, mut cursor, mut slot) = (Vec::new(), None, 0);
        for cmd in &list.commands {
            match &cmd.draw {
                Draw::Text { content, color, .. } => text.push((content.to_string(), color.a)),
                Draw::Box { .. } if cmd.rect.width == 20.0 => slot += 1,
                Draw::Box { .. } if cmd.rect.width == 8.0 => cursor = Some(slot),
                _ => {}
            }
        }
        (text, cursor)
    }

    fn type_text(app: &mut App, text: &str) {
        for _ in text.chars() {
            press(app, Keysym::a, "a");
        }
    }

    /// ADR-0064 with `mask_slots`. Typing, deleting, every frame of a fade, submitting and clearing
    /// run no Lua instruction, leave the VM's heap byte-identical, owe no pass, and change nothing but
    /// the display list.
    #[test]
    fn typing_into_mask_slots_reaches_neither_lua_nor_the_scene() {
        static INSTRUCTIONS: AtomicU32 = AtomicU32::new(0);
        let (mut app, _dir) = slots_app("100");
        let runs = app.client.lua().load("return runs").eval::<u32>().unwrap();
        app.client
            .lua()
            .set_global_hook(
                mlua::HookTriggers { every_nth_instruction: Some(1), ..mlua::HookTriggers::new() },
                |_, _| {
                    INSTRUCTIONS.fetch_add(1, Ordering::Relaxed);
                    Ok(mlua::VmState::Continue)
                },
            )
            .unwrap();
        app.client.lua().load("local a = 1; return a + 1").eval::<u32>().unwrap();
        assert!(INSTRUCTIONS.swap(0, Ordering::Relaxed) > 0, "the hook counts");
        let start = Instant::now();
        let state = |app: &App| {
            (
                app.client.lua().used_memory(),
                format!("{:?}", app.client.scene().surface("prompt").unwrap()),
                app.shaping.font_generation(),
            )
        };
        let before = state(&app);
        let mut lists = vec![painted(&mut app, start).0];
        let mut now = start;
        let keys: [(Keysym, &str); 11] = [
            (Keysym::a, "a"),
            (Keysym::a, "b"),
            (Keysym::a, "\u{1f469}\u{200d}\u{1f680}"),
            (Keysym::BackSpace, "\u{8}"),
            (Keysym::a, "c"),
            (Keysym::a, "d"),
            (Keysym::a, "e"),
            (Keysym::a, "f"),
            (Keysym::Return, "\r"),
            (Keysym::a, "g"),
            (Keysym::Escape, "\u{1b}"),
        ];
        for (key, text) in keys {
            press(&mut app, key, text);
            let mut fading = true;
            // A 100 ms fade is 8 frames at 60 Hz.
            for _ in 0..8 {
                let list;
                (list, fading) = painted(&mut app, now);
                lists.push(list);
                assert!(!app.client.re_resolve_if_dirty(), "{key:?} owed a pass");
                assert!(app.animation_frames_due.is_empty(), "{key:?} owed a tick");
                assert!(state(&app) == before, "{key:?} changed the heap, the scene or the fonts");
                now += Duration::from_millis(16);
                if !fading {
                    break;
                }
            }
            assert!(!fading, "{key:?} fades past its duration");
        }
        assert_eq!(INSTRUCTIONS.load(Ordering::Relaxed), 0, "Lua ran");
        lists.dedup();
        assert!(lists.len() > 20, "the fades were painted: {}", lists.len());
        assert_eq!(app.client.lua().load("return runs").eval::<u32>().unwrap(), runs);
        assert_eq!(runs % 12, 0, "three templates, four slots, on every resolve: {runs}");
    }

    /// A looping cursor's ticks, what they lay out and allocate and every signal Lua reads are the same
    /// whatever is typed. One app over whole loops, so each text meets the same phases.
    #[test]
    fn a_looping_cursor_ticks_the_same_whatever_is_typed() {
        fn cells(tree: &ResolvedNode) -> String {
            let below: String = tree.children.iter().map(cells).collect();
            format!("({} {:?} {}{below})", tree.kind, tree.rect, tree.tweens.len())
        }
        let (mut app, _dir) = slots_app("60");
        let (due, typing) = (["prompt".to_string()], app.masked_field("prompt"));
        let mut now = Instant::now() + Duration::from_secs(60);
        app.client.tick_animations(&due, now);
        let mut traces = Vec::new();
        for typed in ["", "", "a", "aaaa", "aaaaaaaaa", ""] {
            let mut trace = Vec::new();
            // The cursor's loop is 200 ms.
            for step in 0..20 {
                now += Duration::from_millis(10);
                type_text(&mut app, typed.get(step..step + 1).unwrap_or_default());
                painted(&mut app, now);
                let heap = app.client.lua().used_memory() as i64;
                let ticked = app.client.tick_animations(&due, now);
                let grown = app.client.lua().used_memory() as i64 - heap;
                let tree = app.client.scene().surface("prompt").unwrap();
                let mut hold = None;
                let frames = tree.needs_frames(now, &mut hold, typing);
                let seen = (cells(tree), layout::region::overlay_input_regions(tree, (0, 0)));
                trace.push((ticked, grown, frames, hold.is_some(), seen, app.client.re_resolve_if_dirty()));
            }
            let read = r#"local g = geometry("field"):get()
                return table.concat({ g.x, g.y, g.width, g.height, tostring(settled("field"):get()), runs }, " ")"#;
            traces.push((trace, app.client.lua().load(read).eval::<String>().unwrap()));
            press(&mut app, Keysym::Escape, "\u{1b}");
        }
        assert!(traces[0].0.iter().any(|step| step.2) && traces[0].0.iter().any(|step| step.3), "it moves and holds");
        assert!(traces.iter().all(|trace| *trace == traces[0]), "what was typed changed the trace");
    }

    /// `filled` fades in and out, the cursor sits on the slot the next grapheme fills, and every wipe
    /// clears the slots at once.
    #[test]
    fn mask_slots_follow_the_typed_text() {
        let (mut app, _dir) = slots_app("{ duration = 100, easing = 'linear' }");
        let mut now = Instant::now();
        let shown =
            |shows: &(Vec<(String, f32)>, Option<usize>)| shows.0.iter().map(|t| t.0.clone()).collect::<String>();
        assert_eq!(shows(&mut app, now), (vec![], Some(1)), "nothing typed: the cursor waits on the first slot");

        type_text(&mut app, "aa");
        assert_eq!(shows(&mut app, now), (vec![], Some(3)), "the cursor moves at once, the fade has not begun");
        now += Duration::from_millis(50);
        let half = shows(&mut app, now);
        assert_eq!(shown(&half), "*1*2");
        now += Duration::from_millis(50);
        let whole = shows(&mut app, now);
        assert!((half.0[0].1 * 2.0 - whole.0[0].1).abs() < 0.01, "{half:?} is half of {whole:?}");
        assert!(!painted(&mut app, now).1, "a finished fade asks for no frame");

        press(&mut app, Keysym::BackSpace, "\u{8}");
        assert_eq!(shows(&mut app, now).1, Some(2));
        now += Duration::from_millis(50);
        assert_eq!(shown(&shows(&mut app, now)), "*1*2", "still fading out");
        // Typed again half way out: it turns round from the level on screen.
        type_text(&mut app, "a");
        assert_eq!(shows(&mut app, now).0[1].1, half.0[1].1);
        now += Duration::from_millis(100);
        type_text(&mut app, "aaaaa");
        shows(&mut app, now);
        now += Duration::from_millis(100);
        assert_eq!(shows(&mut app, now), ((1..=4).map(|i| (format!("*{i}"), whole.0[0].1)).collect(), None), "full");

        press(&mut app, Keysym::Return, "\r");
        assert_eq!(shows(&mut app, now), (vec![], Some(1)), "submitting clears every slot at once");
        type_text(&mut app, "a");
        now += Duration::from_millis(100);
        press(&mut app, Keysym::Escape, "\u{1b}");
        assert_eq!(shows(&mut app, now), (vec![], Some(1)), "so does Escape");

        type_text(&mut app, "a");
        assert!(!app.step_mask_slots("elsewhere", now), "another surface moves nothing");
        app.focus_secure_submit(None);
        assert_eq!(
            shows(&mut app, now + Duration::from_millis(200)),
            (vec![], None),
            "without the keyboard, only `empty`"
        );
    }

    #[test]
    fn an_unmasked_field_shows_its_text_and_no_slot() {
        let (mut app, _dir) = slots_app("nil");
        type_text(&mut app, "aa");
        assert_eq!(shows(&mut app, Instant::now()).0.len(), 2, "no `fade` lights a slot at once");
        app.client.lua().load("masked:set(false)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.prune_secure_focus_after_resolve();
        type_text(&mut app, "aaa");
        assert_eq!(shows(&mut app, Instant::now()), (vec![("aaa".into(), 1.0)], None));
        assert!(app.focus.secure.as_ref().unwrap().slots.0.is_empty(), "a revealed field keeps no levels");
    }

    /// A cursor that holds while a fade's callback is pending still owes no tick; one that moves does.
    #[test]
    fn a_tween_that_moves_under_a_fades_callback_ticks_on_it() {
        for (to, moves) in [("1", false), ("0.2", true)] {
            let frames = format!("keyframes = {{ 1, {{ value = {to}, duration = 60000 }} }}");
            let i = SLOTS.find("keyframes = {").unwrap();
            let end = i + SLOTS[i..].find('\n').unwrap();
            let field = format!("{}{frames},{}", &SLOTS[..i], &SLOTS[end..]).replace("FADE", "100");
            let (mut app, _dir) = prompt_app(&field);
            arm(&mut app);
            app.surfaces[0].map_state = crate::wayland::surface::MapState::Mapped;
            (app.surfaces[0].frame_pending, app.surfaces[0].frame_ticks) = (true, false);
            app.repaint_mapped_surfaces_where(|_| true);
            assert_eq!((app.surfaces[0].frame_ticks, app.surfaces[0].paint_deferred), (moves, true), "to {to}");
        }
    }
}
