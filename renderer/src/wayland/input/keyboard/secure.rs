//! `secure_submit` fields: which one is armed, the keystrokes that fill its `SecureBuffer`, and
//! the `SecureSubmit` frame they become without a Lua value holding plaintext (ADR-0005/0027).

use shared::{debug, error, warn};

use super::*;
use crate::layout::secure_submit::sole_secure_submit_in_scope;
use crate::lua::call_logged;

/// `on_cancel` of the reachable focused field. Escape reaches Lua; the secret never does
/// (ADR-0005).
pub(super) fn secure_on_cancel(tree: &layout::ResolvedNode, field: &FocusedField) -> Option<Function> {
    let mut stack = vec![tree];
    while let Some(node) = stack.pop() {
        if !node.visible || node.leaving {
            continue;
        }
        if node.id == field.id
            && let Some(node::PaintStyle::TextField { target: Some(found), .. }) = &node.paint
            && field.matches_target(found)
        {
            return match node.properties.get("on_cancel") {
                Some(Value::Function(f)) => Some(f.clone()),
                _ => None,
            };
        }
        stack.extend(node.content_children().rev());
    }
    None
}

/// A secure submit frame, or `None` when the field is empty or its capability unknown (ADR-0050
/// decision 4); the buffer is zeroized on every branch.
///
/// Every refusal logs: a dropped submit looks like a lock screen that stopped accepting the
/// password, and nothing downstream can report it. No branch names the secret or its length.
fn submit_frame_for(
    generation_id: u32,
    target: &node::SecureSubmitTarget,
    buffer: &mut shared::SecureBuffer,
) -> Option<RendererFrame> {
    // Empty joins an open network (ADR-0029); anywhere else it is no password, and to lock or
    // polkit it would spend a PAM attempt and the `pam_unix` failure delay.
    if buffer.is_empty() && (&*target.capability, &*target.action) != ("network", "connect") {
        debug!(2; "secure submit to {}/{} dropped: the field is empty", target.capability, target.action);
        buffer.zeroize();
        return None;
    }
    let Some(capability) = shared::Capability::from_name(&target.capability) else {
        warn!("secure submit to {}/{} dropped: no such capability", target.capability, target.action);
        buffer.zeroize();
        return None;
    };
    Some(secure_submit_frame(generation_id, capability, &target.action, target.name.as_deref(), buffer))
}

/// The focused `secure_submit` field and the keystrokes typed into it (ADR-0005/0009/0027). The
/// buffer lives inside the focus, so no plaintext can outlive it: dropping zeroizes.
pub(in crate::wayland) struct SecureFocus {
    pub(super) field: FocusedField,
    pub(super) buffer: shared::SecureBuffer,
    /// The field is `masked = false`, so paint may draw `buffer` (see [`follow_mask`]).
    pub(super) revealed: bool,
}

impl std::ops::Deref for SecureFocus {
    type Target = FocusedField;
    fn deref(&self) -> &FocusedField {
        &self.field
    }
}

/// Sole writer of `focused_secure_submit`, for `leave`, capability removal and pointer retarget. A
/// field change replaces the focus and so scrubs, even between nodes sharing a destination;
/// re-arming the same node keeps it (ADR-0050 decision 4).
/// Free for unit-testing without Wayland, as with [`secure_submit_frame`].
pub(super) fn retarget_secure_submit(focused: &mut Option<SecureFocus>, next: Option<FocusedField>) {
    if focused.as_deref() != next.as_ref() {
        *focused = next.map(|field| SecureFocus { field, buffer: shared::SecureBuffer::new(), revealed: false });
    }
}

/// Follows the field's `masked`; returns whether that changed. Unmasking scrubs the buffer, so a
/// password typed before an echo-on prompt arrived is never drawn when the prompt unmasks the field.
fn follow_mask(focus: &mut SecureFocus, masked: bool) -> bool {
    if focus.revealed != masked {
        return false;
    }
    if !masked {
        focus.buffer.zeroize();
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
                && super::focus::secure_target_at(tree, field.id).is_some_and(|target| field.matches_target(target))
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
/// `wl_surface`. Both clauses are required: defect 2 left a field on a `keyboard_interactivity =
/// none` panel armed, and defect 3 left a destroyed lock-screen field armed because no `leave` was
/// guaranteed. Use the same parent-plus-popup `scope` as [`sole_secure_submit_in_scope`], or enter
/// could arm a field the next key prunes.
fn focus_is_still_armed(field: &FocusedField, scope: &[String], its_surface_is_live: bool) -> bool {
    scope.contains(&field.surface_id) && its_surface_is_live
}

/// Build a `RendererFrame::SecureSubmit` (ADR-0005/ADR-0027). Read once with `expose_secret`, then
/// zeroize before the frame leaves this thread; the socket thread scrubs its copy after its wire
/// write in `crate::socket::pump`. Kept free for unit-testing without a live `wl_surface`.
fn secure_submit_frame(
    generation_id: u32,
    capability: shared::Capability,
    action: &str,
    name: Option<&str>,
    buffer: &mut shared::SecureBuffer,
) -> RendererFrame {
    let frame = RendererFrame::SecureSubmit(SecureSubmit {
        generation_id,
        capability,
        action: action.to_string(),
        name: name.map(str::to_owned),
        secret: buffer.expose_secret().to_vec(),
    });
    buffer.zeroize();
    frame
}

impl App {
    /// Every write to `focused_secure_submit` in this file, funnelled so [`retarget_secure_submit`]
    /// enforces the buffer's lifetime; assigning the field directly anywhere else reopens the leak
    /// that function closes.
    pub(in crate::wayland) fn focus_secure_submit(&mut self, mut next: Option<FocusedField>) {
        // ponytail: input between a polkit id change and the frame that shows the new request is
        // bound to the new request. Upgrade: hold polkit input until the prompt presents it.
        if let Some(field) = &mut next
            && field.target.capability == "polkit"
        {
            field.target.name.clone_from(&self.client.polkit_request_id);
        }
        if self.focused_secure_submit.as_deref() != next.as_ref() {
            self.repeating = None;
        }
        if next.is_some()
            && let Some(field) = self.focused_text_field.as_mut()
        {
            field.history.clear();
        }
        self.mark_focused_secure_submit_changed();
        if let Some(ref next_field) = next {
            self.mark_field_input_changed(&next_field.surface_id);
        }
        retarget_secure_submit(&mut self.focused_secure_submit, next);
        self.follow_secure_mask();
        self.invalidate_text_input_focus();
    }

    /// Applies the focused field's current `masked` through [`follow_mask`].
    fn follow_secure_mask(&mut self) {
        let Some(field) = self.focused_secure_submit.as_ref() else {
            return;
        };
        let masked = self
            .client
            .scene()
            .surface(&field.surface_id)
            .is_none_or(|tree| super::focus::secure_field_masked(tree, field.id));
        if let Some(focus) = self.focused_secure_submit.as_mut()
            && follow_mask(focus, masked)
        {
            self.mark_focused_secure_submit_changed();
        }
    }

    /// Ask [`focus_on_enter`] over scoped trees; called both on `enter` and when trees change under
    /// an existing focus.
    pub(super) fn field_the_scope_declares(
        &self,
        scope: &[String],
        current: Option<&FocusedField>,
    ) -> Option<FocusedField> {
        let trees = self.scoped_trees(scope);
        focus_on_enter(&trees, current)
    }

    /// Arm a newly visible sole `secure_submit` when the tree changes under existing focus. Enter
    /// alone misses the network prompt: the bar receives its one `enter` when the panel opens, then
    /// a click sets `network.password_ssid` and reveals the field without moving focus. Changing
    /// layer `keyboard_interactivity` instead breaks the popup grab; niri dismissed that popup in
    /// the same frame the field armed. Only arm when empty; [`sole_secure_submit_in_scope`] refuses
    /// to guess among several fields (ADR-0050 decision 4).
    pub(in crate::wayland) fn arm_secure_focus_if_the_scope_now_declares_one(&mut self, scope: &[String]) {
        if self.focused_secure_submit.is_some() || self.keyboard_focus.is_none() {
            return;
        }
        let Some(field) = self.field_the_scope_declares(scope, None) else {
            return;
        };
        // Destroyed surfaces may retain `keyboard_focus` without a `leave`; arming would scrub and
        // re-arm on every pass.
        if !self.surface_is_live(&field.surface_id) {
            return;
        }
        debug!(
            "{}'s `secure_submit` field ({}/{}) became typable under the keyboard focus already held",
            field.surface_id, field.target.capability, field.target.action
        );
        self.focus_secure_submit(Some(field));
    }

    /// Drop stale secure focus and scrub its half-typed secret before every keystroke; all
    /// transitions use [`App::focus_secure_submit`], even when no `leave` followed.
    pub(in crate::wayland::input) fn prune_secure_focus(&mut self) {
        let Some(field) = self.focused_secure_submit.as_ref() else {
            return;
        };
        if focus_is_still_armed(field, &self.keyboard_focus_scope(), self.surface_is_live(&field.surface_id)) {
            return;
        }
        debug!(
            2; "the focused secure_submit field is no longer the one receiving keys; dropping it and scrubbing its buffer"
        );
        self.focus_secure_submit(None);
    }

    pub(in crate::wayland) fn prune_secure_focus_after_resolve(&mut self) {
        if let Some(field) = self.focused_secure_submit.as_deref() {
            let declared = self
                .client
                .scene()
                .surface(&field.surface_id)
                .and_then(|tree| super::focus::secure_target_at(tree, field.id));
            if !declared.is_some_and(|target| field.matches_target(target)) {
                self.focus_secure_submit(None);
            } else if field.target.capability == "polkit" && field.target.name != self.client.polkit_request_id {
                self.focus_secure_submit(Some(field.clone()));
            }
        }
        self.follow_secure_mask();
    }

    /// Poll-turn cleanup for a destroyed surface. Only liveness is checked here: checking routing
    /// would disarm a multi-field press before its matching `enter`, which `sole_secure_submit`
    /// cannot re-choose. This bounds plaintext residency when lock teardown gets no `leave`.
    pub(in crate::wayland) fn drop_secure_focus_if_its_surface_is_gone(&mut self) {
        let gone = self.focused_secure_submit.as_ref().is_some_and(|field| !self.surface_is_live(&field.surface_id));
        if gone {
            debug!(2; "the surface holding the focused secure_submit field is gone; dropping it and scrubbing its buffer");
            self.focus_secure_submit(None);
            // No `leave` follows either, so no press held there may be released into what is left
            // (`focus_secure_submit` clears `repeating`). Not `keyboard_lost`: the keyboard may stay
            // on a parent, with its modifiers still held.
            self.pressed_keys.clear();
        }
    }

    /// Appends typed or pasted text, cut to the focused field's `max_length`.
    pub(in crate::wayland::input) fn push_secure_text(&mut self, text: &str) {
        let max = self.focused_secure_submit.as_ref().and_then(|f| self.field_max_length(&f.surface_id, f.id));
        if let Some(focus) = self.focused_secure_submit.as_mut() {
            push_limited(&mut focus.buffer, text, max);
        }
    }

    /// Apply one secure key (ADR-0005). Focus is the destination gate; masked fields without one
    /// are never focused. Bytes go `KeyEvent` → native `SecureBuffer` → Supervisor, never Lua.
    pub(super) fn apply_secure_key(&mut self, event: &KeyEvent, repeat: bool) {
        let action = key_action(event, repeat, self.held.ctrl, self.held.shift);
        if !super::focus::secure_key_reaches_field(
            self.focused_control.as_ref(),
            self.focused_secure_submit.as_deref(),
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
                && !self.focused_text_field.as_ref().is_some_and(|field| self.text_field_takes_keys(field))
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
                if let Some(focus) = self.focused_secure_submit.as_mut() {
                    focus.buffer.pop_grapheme();
                }
            }
            KeyAction::Erase(_) => {}
            // Scrub through the transition seam, then re-arm: `on_cancel` may keep the prompt open.
            KeyAction::Clear => {
                let cleared = self.focused_secure_submit.as_ref().is_some_and(|f| !f.buffer.is_empty());
                let field = self.focused_secure_submit.as_deref().cloned();
                self.focus_secure_submit(None);
                self.focus_secure_submit(field.clone());
                if let Some(field) = field
                    && let Some(on_cancel) =
                        self.client.scene().surface(&field.surface_id).and_then(|tree| secure_on_cancel(tree, &field))
                {
                    call_logged(&on_cancel, cleared, format_args!("{}: on_cancel", field.surface_id));
                }
            }
            KeyAction::Submit => self.finish_secure_submit(),
            // Password prompts have no navigation, and a masked field has no caret to move: a
            // position in a secret is a position the tree must never hold (ADR-0064).
            KeyAction::Move(_) | KeyAction::SelectAll | KeyAction::Undo | KeyAction::Redo | KeyAction::Ignore => {}
        }
    }

    /// Build and queue a completed `secure_submit`; [`submit_frame_for`] reads once and scrubs on
    /// both the destination-missing and empty-buffer paths (ADR-0050 decision 4).
    pub(in crate::wayland::input) fn finish_secure_submit(&mut self) {
        // The log must separate "the password went nowhere" from "you submitted an empty field".
        let Some(focus) = self.focused_secure_submit.as_mut() else {
            debug!(
                2; "secure_submit dropped: no focused textfield named a capability and action to address it to, so nothing was sent"
            );
            return;
        };
        let nothing_typed = focus.buffer.is_empty();
        let target = focus.field.target.clone();
        let Some(frame) = submit_frame_for(self.generation_id, &target, &mut focus.buffer) else {
            if nothing_typed {
                debug!(2; "secure_submit to {}/{} dropped: nothing had been typed", target.capability, target.action)
            } else {
                error!(
                    "secure_submit to {}/{} dropped for no recorded reason; this is a bug",
                    target.capability, target.action
                )
            }
            return;
        };
        if let Err(e) = self.outbound_tx.send(frame) {
            error!("failed to queue SecureSubmit for the socket thread: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::hit_node;
    use super::super::tests::{field, key, secure_submit_table, target, textfield, tree_with};
    use super::*;

    #[test]
    fn a_limited_secure_buffer_takes_three_clusters_from_typing_and_paste_alike() {
        let mut buffer = shared::SecureBuffer::new();
        for key in ["a", "b", "c", "d", "e"] {
            push_limited(&mut buffer, key, Some(3));
        }
        push_limited(&mut buffer, "vwxyz", Some(3));
        assert_eq!(buffer.grapheme_count(), 3);
        assert_eq!(buffer.expose_secret(), b"abc");
    }

    #[test]
    fn named_secret_frame_has_only_a_public_name_beside_the_secret_bytes() {
        let mut buffer = shared::SecureBuffer::new();
        buffer.push_str("private");
        let frame = secure_submit_frame(5, shared::Capability::Secrets, "store", Some("mail"), &mut buffer);
        assert!(buffer.is_empty());
        let RendererFrame::SecureSubmit(submit) = frame else { unreachable!() };
        assert_eq!(submit.name.as_deref(), Some("mail"));
        assert_eq!(submit.secret, b"private");
        assert!(!format!("{submit:?}").contains("private"));
    }

    #[test]
    fn a_secure_fields_on_cancel_is_found_by_its_destination_while_reachable() {
        let lua = Lua::new();
        let polkit = node::SecureSubmitTarget {
            capability: "polkit".to_string(),
            action: "authenticate".to_string(),
            name: None,
        };
        let mut field = textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate")));
        let on_cancel = lua.create_function(|_, _cleared: bool| Ok(())).unwrap();
        std::rc::Rc::make_mut(&mut field.properties).insert("on_cancel", Value::Function(on_cancel));
        let mut root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 32.0), false);
        root.children.push(field);
        let focused = FocusedField { surface_id: "panel@TEST".into(), id: root.children[0].id, target: polkit };
        assert!(secure_on_cancel(&root, &focused).is_some());
        root.children.push(textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate"))));
        let second = FocusedField { id: root.children[1].id, ..focused.clone() };
        assert!(secure_on_cancel(&root, &second).is_none(), "the first same-target field owns the callback");
        let other =
            node::SecureSubmitTarget { capability: "lock".to_string(), action: "authenticate".to_string(), name: None };
        assert!(
            secure_on_cancel(&root, &FocusedField { target: other, ..focused.clone() }).is_none(),
            "another destination's field"
        );
        root.children[0].visible = false;
        assert!(secure_on_cancel(&root, &focused).is_none(), "a hidden prompt was not the one dismissed");
    }

    fn typed_into(field: FocusedField, text: &str) -> Option<SecureFocus> {
        let mut buffer = shared::SecureBuffer::new();
        buffer.push_str(text);
        Some(SecureFocus { field, buffer, revealed: false })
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

    #[test]
    fn moving_focus_between_two_secure_submit_fields_zeroizes_what_the_first_accumulated() {
        // The credential leak this seam closes: the lock screen's `("lock", "authenticate")` field
        // accumulates a login password, focus moves to the bar's `("network", "connect")` field
        // without an Enter in between, and the next submit used to carry `<login password><psk>`
        // to the network capability.
        let mut focused = typed_into(field("screen@DP-1", "lock", "authenticate"), "hunter2");

        retarget_secure_submit(&mut focused, Some(field("bar@DP-1", "network", "connect")));

        assert_eq!(focused.as_deref(), Some(&field("bar@DP-1", "network", "connect")));
        let buffer = &focused.unwrap().buffer;
        assert!(buffer.is_empty(), "a password typed for one destination must not reach the next one's capability");
    }

    #[test]
    fn the_same_destination_on_a_different_surface_is_a_different_field() {
        // The surface half of the identity is load-bearing: two surfaces may both declare
        // `("lock", "authenticate")` -- a lock screen on each of two monitors does. With the
        // destination alone as the identity, focus moving between them compared equal and the
        // scrub was skipped.
        let mut focused = typed_into(field("screen@eDP-1", "lock", "authenticate"), "hunter2");

        retarget_secure_submit(&mut focused, Some(field("screen@DP-1", "lock", "authenticate")));

        assert!(focused.unwrap().buffer.is_empty(), "a field is its surface as well as its destination");
    }

    #[test]
    fn clearing_focus_zeroizes_the_buffer_and_re_focusing_the_same_field_does_not() {
        // Two halves of the same rule. Clearing is `leave`/`capability_lost`, where no submit is
        // ever coming for the bytes. Re-arming the same destination is a press landing in the field
        // already being typed into (ADR-0050 decision 4), and wiping there would delete half
        // a password mid-entry.
        let mut focused = typed_into(field("screen@TEST", "lock", "authenticate"), "hunter2");

        // `shared/tests/secure_buffer_drop_zeroizes.rs` guarantees the dropped buffer is scrubbed.
        retarget_secure_submit(&mut focused, None);
        assert!(focused.is_none(), "focus leaving with no submit must drop what it accumulated");

        focused = typed_into(field("screen@TEST", "lock", "authenticate"), "hunter2");
        retarget_secure_submit(&mut focused, Some(field("screen@TEST", "lock", "authenticate")));
        let buffer = &focused.unwrap().buffer;
        assert_eq!(buffer.expose_secret(), b"hunter2", "re-focusing the same field must not eat the entry in progress");
    }

    #[test]
    fn a_submit_with_a_focused_target_is_addressed_to_that_capability_and_action() {
        let mut buffer = shared::SecureBuffer::new();
        buffer.push_str("hunter2");
        let target = node::SecureSubmitTarget {
            capability: "polkit".to_string(),
            action: "authenticate".to_string(),
            name: None,
        };

        let frame = submit_frame_for(4, &target, &mut buffer);

        assert_eq!(
            frame,
            Some(RendererFrame::SecureSubmit(SecureSubmit {
                generation_id: 4,
                capability: shared::Capability::Polkit,
                action: "authenticate".to_string(),
                name: None,
                secret: b"hunter2".to_vec(),
            }))
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn an_enter_on_an_empty_field_sends_nothing() {
        // Not free: the Supervisor routes a `("lock", "authenticate")` submit straight into PAM, so
        // an Enter that said nothing spends one of the user's counted attempts.
        let mut buffer = shared::SecureBuffer::new();
        assert_eq!(submit_frame_for(4, &target("lock", "authenticate"), &mut buffer), None);
    }

    #[test]
    fn an_enter_on_an_empty_network_prompt_joins_it_as_open() {
        // ADR-0029: a hidden network's security is unknown, so it prompts; Enter with nothing typed
        // is how an open one is joined.
        let mut buffer = shared::SecureBuffer::new();
        assert_eq!(
            submit_frame_for(4, &target("network", "connect"), &mut buffer),
            Some(RendererFrame::SecureSubmit(SecureSubmit {
                generation_id: 4,
                capability: shared::Capability::Network,
                action: "connect".to_string(),
                name: None,
                secret: Vec::new(),
            }))
        );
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
        app.keyboard_focus = Some("prompt".to_string());
        (app, dir)
    }

    fn arm(app: &mut App) {
        let scope = app.keyboard_focus_scope();
        app.arm_secure_focus_if_the_scope_now_declares_one(&scope);
        assert!(app.focused_secure_submit.is_some());
    }

    fn press(app: &mut App, keysym: Keysym, utf8: &str) {
        app.apply_key(&key(keysym, Some(utf8)), false, Some(1));
    }

    fn push_polkit_request(app: &mut App, request_id: &str) {
        use crate::socket::client::FrameOutcome;

        let state = shared::state::polkit::PolkitState {
            active: !request_id.is_empty(),
            request_id: request_id.into(),
            ..Default::default()
        };
        let frame = shared::SupervisorFrame::StateSnapshot(shared::StateSnapshot {
            capability: "polkit".into(),
            revision: 0,
            payload: serde_json::to_value(state).unwrap(),
        });
        assert_eq!(app.client.handle_frame(frame), FrameOutcome::PolkitRequestChanged);
        app.prune_secure_focus_after_resolve();
    }

    #[test]
    fn enter_sends_the_typed_bytes_to_the_supervisor_once_and_none_to_lua() {
        let (mut app, _dir) =
            prompt_app(r#"textfield { secure_submit = { capability = "polkit", action = "authenticate" } }"#);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.outbound_tx = tx;
        app.generation_id = 9;
        push_polkit_request(&mut app, "1");
        arm(&mut app);
        for text in ["p", "w", "x"] {
            press(&mut app, Keysym::a, text);
        }
        press(&mut app, Keysym::BackSpace, "\u{8}");
        press(&mut app, Keysym::Return, "\r");

        let Ok(RendererFrame::SecureSubmit(submit)) = rx.try_recv() else { panic!("Enter queued no SecureSubmit") };
        assert_eq!(
            (submit.generation_id, submit.capability, submit.action.as_str(), submit.name.as_deref()),
            (9, shared::Capability::Polkit, "authenticate", Some("1"))
        );
        assert!(submit.secret == b"pw", "the frame must carry exactly what was typed, less the erased key");
        assert!(app.focused_secure_submit.as_ref().is_some_and(|f| f.buffer.is_empty()), "armed and scrubbed");
        press(&mut app, Keysym::Return, "\r");
        assert!(rx.try_recv().is_err(), "an Enter on the emptied field sends nothing");
        assert!(app.lua_log().is_empty(), "no key of a secure field reaches on_key");
    }

    #[test]
    fn a_polkit_push_scrubs_and_rearms_a_static_field_without_layout() {
        let (mut app, _dir) =
            prompt_app(r#"textfield { secure_submit = { capability = "polkit", action = "authenticate" } }"#);
        while app.client.re_resolve_if_dirty() {}
        push_polkit_request(&mut app, "1");
        arm(&mut app);
        for (id, expected) in [("2", Some("2")), ("", None)] {
            press(&mut app, Keysym::a, "a");
            assert!(!app.focused_secure_submit.as_ref().unwrap().buffer.is_empty());
            push_polkit_request(&mut app, id);
            assert!(!app.client.re_resolve_if_dirty());
            let focus = app.focused_secure_submit.as_ref().unwrap();
            assert!(focus.buffer.is_empty());
            assert_eq!(focus.target.name.as_deref(), expected);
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
        assert!(app.focused_secure_submit.as_ref().is_some_and(|f| f.buffer.is_empty()), "armed and scrubbed");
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
        let revealed = |app: &App| app.focused_secure_submit.as_ref().unwrap().revealed;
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
    fn a_field_arms_only_under_the_keyboard() {
        // The main loop checks this before calling; the method holds it too.
        let (mut app, _dir) =
            prompt_app(r#"textfield { secure_submit = { capability = "lock", action = "authenticate" } }"#);
        app.keyboard_focus = None;
        app.arm_secure_focus_if_the_scope_now_declares_one(&["prompt".to_string()]);
        assert!(app.focused_secure_submit.is_none(), "no keyboard, no armed field");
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

        app.keyboard_focus = Some("prompt".to_string());
        app.repeat_info = Some((std::time::Duration::ZERO, std::time::Duration::ZERO));
        arm(&mut app);

        let event = key_a(30);
        app.apply_key(&event, false, Some(1));
        app.arm_repeat(event.clone());
        assert!(app.repeating.is_some());
        app.fire_due_repeat();
        assert_eq!(app.focused_secure_submit.as_ref().unwrap().buffer.expose_secret(), b"aa");
        assert!(app.lua_log().is_empty(), "an armed secure field silences on_key");

        // Remove the secure_submit node while keeping the panel surface alive.
        app.client.lua().load("show:set(false)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.prune_secure_focus_after_resolve();

        assert!(app.surface_is_live("prompt"), "the surface stayed alive");
        assert!(app.focused_secure_submit.is_none());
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

        app.keyboard_focus = Some("prompt".to_string());
        app.repeat_info = Some((std::time::Duration::ZERO, std::time::Duration::ZERO));
        arm(&mut app);

        let event = key_a(30);
        app.apply_key(&event, false, Some(1));
        app.arm_repeat(event.clone());
        assert!(app.repeating.is_some());

        // Focus moves before a resolve prune (e.g. scope changed before next turn's repeat fires).
        app.keyboard_focus = Some("other".to_string());
        app.fire_due_repeat();

        assert!(app.focused_secure_submit.is_none());
        assert!(app.repeating.is_none());
        assert!(app.lua_log().is_empty(), "the held repeat must not leak into the newly focused surface");

        // A fresh press while secure focus is stale prunes secure focus and reaches the new surface.
        app.keyboard_focus = Some("prompt".to_string());
        arm(&mut app);
        app.keyboard_focus = Some("other".to_string());
        app.apply_key(&event, false, Some(2));
        assert!(app.focused_secure_submit.is_none());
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
        assert!(app.focused_secure_submit.as_ref().unwrap().buffer.is_empty());

        // `drop_secure_focus_if_its_surface_is_gone` still clears repeat via `focus_secure_submit(None)`.
        app.apply_key(&event, false, Some(3));
        app.arm_repeat(event);
        assert!(app.repeating.is_some());
        app.keyboard_focus = None;
        app.drop_role_object(0);
        assert!(!app.surface_is_live("prompt"));
        app.drop_secure_focus_if_its_surface_is_gone();
        assert!(app.focused_secure_submit.is_none());
        assert!(app.repeating.is_none());
    }
}
