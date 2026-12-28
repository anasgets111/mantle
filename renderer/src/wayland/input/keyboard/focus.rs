//! Keyboard focus for named controls, using the retained scene's node identity.

use super::*;
use crate::layout::node::fields::{common, pointer};
use crate::lua::call_logged;
use crate::wayland::surface::TrackedRole;
use shared::debug;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::wayland) struct FocusedControl {
    pub surface_id: String,
    pub id: layout::scene::NodeId,
    pub kind: ControlKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::wayland) enum ControlKind {
    Plain,
    Masked,
    Button,
}

/// Which surface, field or control holds the keyboard, and the drafts and arming state that go
/// with it. The main loop's `settle_focus_after_resolve` and `settle_focus_after_turn` keep it current.
pub(in crate::wayland) struct Focus {
    /// Focused surface instance id (ADR-0050); `input::keyboard::focus_is_still_armed` requires a
    /// `secure_submit` field's declaring surface to match it.
    pub(in crate::wayland) keyboard: Option<String>,
    /// Focused `secure_submit` field and declaring surface, set by a textfield press or sole-field
    /// keyboard focus (ADR-0050 decision 4). `None` means no frame; writes go through
    /// [`App::focus_secure_submit`], which [`SecureSlot`] enforces.
    pub(in crate::wayland) secure: SecureSlot,
    /// The `secure_submit` fields under the keyboard when last looked at, disabled ones too. One among them
    /// never takes the keys from a control (ADR-0085 decision 5); its `name` may be bound, so it does not
    /// count there ([`FocusedField::is_at`]).
    pub(in crate::wayland) shown_secure: Vec<FocusedField>,
    /// The `secure_submit` field disarmed while still shown, as one disabled while its answer is checked:
    /// no plain field takes a key unasked until it hides, arms again, another prompt appears or the user
    /// picks a field. Its target is the one it was disarmed with, which finds it again when it is rebuilt or
    /// the keyboard moves to its copy ([`App::follow_held_secure`]).
    pub(in crate::wayland) held_secure: Option<FocusedField>,
    /// Focused plain `textfield` and its draft, the unmasked half (ADR-0092). Focused by a press or
    /// otherwise; sole-field `enter` fallback cannot serve multiple reply boxes.
    ///
    /// Mutually exclusive with `secure`; the innermost textfield is one kind.
    pub(in crate::wayland) text_field: Option<FocusedTextField>,
    /// Text and selection of plain fields that lost focus to another field, until their node goes (ADR-0108).
    pub(in crate::wayland) parked_drafts: HashMap<(String, layout::scene::NodeId), (String, (usize, usize))>,
    /// `initial_text` seeds of fields whose surface has no `wl_surface` yet; applied once it has one.
    pub(in crate::wayland) pending_seeds: Vec<(layout::scene::NodeId, String)>,
    pub(in crate::wayland) control: Option<FocusedControl>,
    /// The `autofocus` control last seen, so one the user left is not re-armed until the keyboard re-enters.
    pub(in crate::wayland) armed_control: Option<(String, layout::scene::NodeId)>,
    /// The plain field Escape last cancelled, which `autofocus` skips until the keyboard re-enters or it hides.
    pub(in crate::wayland) cancelled_field: Option<(String, layout::scene::NodeId)>,
    /// The `autofocus` field left for another field: skipped while that one is still there, and resumed
    /// with its draft once it is not. Ends as `cancelled_field` does.
    pub(in crate::wayland) left_autofocus: Option<(String, layout::scene::NodeId)>,
    /// The surface `keyboard_interactivity` armed while no surface here held the keyboard; its focus
    /// waits for `enter` (#130).
    pub(in crate::wayland) awaiting_keyboard: Option<String>,
    /// Whether `control` was last moved by Tab or an AT action, which alone draw the outline.
    pub(in crate::wayland) visible: bool,
}

impl Focus {
    /// Whether a `secure_submit` field has the keys, or holds them while its answer is checked.
    pub(in crate::wayland) fn secure_claims_keys(&self) -> bool {
        self.secure.is_some() || self.held_secure.is_some()
    }

    pub(in crate::wayland) fn new() -> Self {
        Self {
            keyboard: None,
            secure: SecureSlot::EMPTY,
            shown_secure: Vec::new(),
            held_secure: None,
            text_field: None,
            parked_drafts: HashMap::new(),
            pending_seeds: Vec::new(),
            control: None,
            armed_control: None,
            cancelled_field: None,
            left_autofocus: None,
            awaiting_keyboard: None,
            visible: false,
        }
    }
}

#[derive(Clone)]
struct Control {
    focus: FocusedControl,
    masked: Option<node::SecureSubmitTarget>,
}

/// The control `node` itself is, with a masked field's target.
fn control_kind(node: &layout::ResolvedNode) -> Option<(ControlKind, Option<node::SecureSubmitTarget>)> {
    if !(node.rect.width > 0.0 && node.rect.height > 0.0) {
        return None;
    }
    match focused_field(&[node]) {
        Some(FieldTarget::Plain { .. }) => Some((ControlKind::Plain, None)),
        Some(FieldTarget::Masked { target, .. }) => Some((ControlKind::Masked, Some(target))),
        _ => layout::scene::is_named_control(node).then_some((ControlKind::Button, None)),
    }
}

fn controls(surface_id: &str, node: &layout::ResolvedNode, out: &mut Vec<Control>) {
    if !node.visible || node.leaving {
        return;
    }
    if let Some((kind, masked)) = control_kind(node) {
        out.push(Control { focus: FocusedControl { surface_id: surface_id.to_owned(), id: node.id, kind }, masked });
    }
    for child in node.content_children() {
        controls(surface_id, child, out);
    }
}

/// The first control Tab reaches on `tree` that `matches`: never a masked or disabled field.
pub(super) fn first_focusable(
    surface_id: &str,
    tree: &layout::ResolvedNode,
    matches: impl Fn(&layout::ResolvedNode) -> bool,
) -> Option<FocusedControl> {
    fn walk(
        node: &layout::ResolvedNode,
        matches: &impl Fn(&layout::ResolvedNode) -> bool,
    ) -> Option<(layout::scene::NodeId, ControlKind)> {
        if !node.visible || node.leaving {
            return None;
        }
        let kind = matches(node).then(|| control_kind(node)).flatten().map(|(kind, _)| kind);
        match kind {
            Some(ControlKind::Plain) => return Some((node.id, ControlKind::Plain)),
            // A textfield that is not a plain field takes no focus, whatever name and key handler it has.
            Some(ControlKind::Button) if node.kind != "textfield" => return Some((node.id, ControlKind::Button)),
            _ => {}
        }
        node.content_children().find_map(|child| walk(child, matches))
    }
    let (id, kind) = walk(tree, &matches)?;
    Some(FocusedControl { surface_id: surface_id.to_owned(), id, kind })
}

fn next_index(len: usize, current: Option<usize>, backwards: bool) -> usize {
    match (current, backwards) {
        (Some(index), true) => (index + len - 1) % len,
        (Some(index), false) => (index + 1) % len,
        (None, true) => len - 1,
        (None, false) => 0,
    }
}

/// `None` when no control can take Tab; else whether focus moved. Tab on the only control, while it
/// holds focus, moves nothing (`Some(false)`) but still shows the outline and reaches `on_key`.
fn dispatch_tab(
    controls: &[Control],
    current: Option<&FocusedControl>,
    backwards: bool,
    mut focus: impl FnMut(Control),
) -> Option<bool> {
    if controls.is_empty() {
        return None;
    }
    let current = current.and_then(|focus| controls.iter().position(|control| &control.focus == focus));
    let next = next_index(controls.len(), current, backwards);
    let moved = Some(next) != current;
    if moved {
        focus(controls[next].clone());
    }
    Some(moved)
}

/// Enter and Space are consumed on repeat too, but activate once per press. The press serial
/// arms a popup grab as a pointer press would.
fn dispatch_activation(
    focus: &FocusedControl,
    keysym: Keysym,
    repeat: bool,
    serial: Option<u32>,
    mut activate: impl FnMut(Option<super::super::pointer::ArmedSerial>),
) -> bool {
    if !matches!(keysym, Keysym::Return | Keysym::KP_Enter | Keysym::space) {
        return false;
    }
    if !repeat {
        activate(
            serial.map(|serial| super::super::pointer::ArmedSerial { serial, instance_id: focus.surface_id.clone() }),
        );
    }
    true
}

fn centre(rect: LogicalRect) -> crate::geometry::LogicalPoint {
    crate::geometry::LogicalPoint { x: rect.width / 2.0, y: rect.height / 2.0 }
}

fn find(node: &layout::ResolvedNode, id: layout::scene::NodeId) -> Option<(&layout::ResolvedNode, LogicalRect)> {
    let path = layout::hit::path_to_node(node, id)?;
    Some((*path.last()?, layout::hit::absolute_rect(&path)?))
}

pub(in crate::wayland) fn secure_id(
    node: &layout::ResolvedNode,
    target: &node::SecureSubmitTarget,
) -> Option<layout::scene::NodeId> {
    if !node.visible || node.leaving {
        return None;
    }
    if let Some(node::PaintStyle::TextField { target: Some(current), .. }) = &node.paint
        && current == target
        && !node.is_disabled_field()
    {
        return Some(node.id);
    }
    node.content_children().find_map(|child| secure_id(child, target))
}

pub(in crate::wayland) fn secure_target_at(
    root: &layout::ResolvedNode,
    id: layout::scene::NodeId,
) -> Option<&node::SecureSubmitTarget> {
    let (node, _) = find(root, id)?;
    match node.paint.as_ref()? {
        node::PaintStyle::TextField { target: Some(target), .. } if !node.is_disabled_field() => Some(target),
        _ => None,
    }
}

/// The node's `masked`; a node that is gone or not a textfield counts as masked.
pub(in crate::wayland) fn secure_field_masked(root: &layout::ResolvedNode, id: layout::scene::NodeId) -> bool {
    match find(root, id).and_then(|(node, _)| node.paint.as_ref()) {
        Some(node::PaintStyle::TextField { masked, .. }) => *masked,
        _ => true,
    }
}

fn secure_focus_accepts_keys(control: Option<&FocusedControl>, field: Option<&FocusedField>) -> bool {
    let Some(field) = field else { return false };
    let Some(control) = control else { return true };
    control.surface_id == field.surface_id && control.id == field.id && control.kind == ControlKind::Masked
}

/// Whether this Escape press reaches the surface: a fresh press without Ctrl, and no focused field with
/// something to do. Plain `(has text, composing, has on_cancel)`; secure `(buffer non-empty, has on_cancel)`.
pub(super) fn surface_gets_escape(
    repeat: bool,
    ctrl: bool,
    plain: Option<(bool, bool, bool)>,
    secure: Option<(bool, bool)>,
) -> bool {
    !repeat
        && !ctrl
        && !plain.is_some_and(|(text, composing, cancels)| text || composing || cancels)
        && !secure.is_some_and(|(filled, cancels)| filled || cancels)
}

/// [`surface_gets_escape`]'s `plain` tuple for a field whose Escape follows `escape`: `Blur` always
/// acts, `Pass` never does, so the key reaches `on_key` and `on_escape` with the draft intact.
pub(super) fn plain_escape(escape: Escape, text: bool, composing: bool, cancels: bool) -> (bool, bool, bool) {
    match escape {
        Escape::Clear => (text, composing, cancels),
        Escape::Blur => (true, composing, cancels),
        Escape::Pass => (false, composing, false),
    }
}

/// `on_escape` of the first popup in `scope` (focused surface first, then popups deepest-first) that
/// declares it, else the focused surface's. Siblings resolve in tracked order.
pub(super) fn escape_handler<'a>(trees: &[(&'a str, &layout::ResolvedNode)]) -> Option<(&'a str, Function)> {
    trees.iter().skip(1).chain(trees.first()).find_map(|(id, tree)| {
        crate::layout::node::fields::closable::on_escape.read(&tree.properties).ok().flatten().map(|f| (*id, f))
    })
}

/// A button holding focus blocks typing into the retained password, not Escape.
pub(super) fn secure_key_reaches_field(
    control: Option<&FocusedControl>,
    field: Option<&FocusedField>,
    clears: bool,
) -> bool {
    field.is_some() && (clears || secure_focus_accepts_keys(control, field))
}

fn retained_typing_control(
    field: Option<&FocusedTextField>,
    scope: &[String],
    live: bool,
    root: Option<&layout::ResolvedNode>,
) -> Option<FocusedControl> {
    let field = field.filter(|field| field.typing && live && scope.contains(&field.surface_id))?;
    let (node, _) = find(root?, field.id)?;
    matches!(focused_field(&[node]), Some(FieldTarget::Plain { .. })).then(|| FocusedControl {
        surface_id: field.surface_id.clone(),
        id: field.id,
        kind: ControlKind::Plain,
    })
}

/// The node the engine outlines: control focus that Tab or an AT action moved, never focus from a
/// press, `autofocus` or a `focus_target(name)` request from a click.
fn outline(
    focused: Option<&FocusedControl>,
    visible: bool,
    surface_id: &str,
    in_scope: bool,
) -> Option<layout::scene::NodeId> {
    focused.filter(|focused| visible && in_scope && focused.surface_id == surface_id).map(|focused| focused.id)
}

/// Whether an `autofocus` control takes focus now: only the first time it is seen since `armed` was
/// cleared, and only with no control focused, so one the user left is never pulled back.
pub(super) fn should_arm_control(
    armed: &mut Option<(String, layout::scene::NodeId)>,
    control: &FocusedControl,
    nothing_focused: bool,
) -> bool {
    let key = (control.surface_id.clone(), control.id);
    armed.replace(key.clone()) != Some(key) && nothing_focused
}

/// First `autofocus = true` control in scope document order (ADR-0112); duplicate search boxes are a
/// config mistake, so deterministic order beats refusing both. A hidden subtree is skipped whole (ADR-0124).
pub(super) fn autofocus_in_scope(scope: &[(&str, &layout::ResolvedNode)]) -> Option<FocusedControl> {
    let on = |node: &layout::ResolvedNode| common::autofocus.read(&node.properties).is_ok_and(|on| on);
    scope.iter().find_map(|(surface_id, tree)| first_focusable(surface_id, tree, on))
}

pub(super) fn should_arm_autofocus(
    secure_armed: bool,
    typing_restored: bool,
    control: Option<&FocusedControl>,
) -> bool {
    !secure_armed && !typing_restored && control.is_none()
}

impl App {
    /// Give the keyboard to `autofocus` (ADR-0112).
    pub(super) fn arm_autofocus(&mut self, scope: &[String]) {
        let control = autofocus_in_scope(&self.scoped_trees(scope));
        // ADR-0102 decision 2: a field Escape cancelled stays left until the panel next gets the keys
        // (#146). Another candidate in its scope, or none (it hid), ends the hold, so a reshown field arms.
        let candidate = control.as_ref().map(|control| (control.surface_id.clone(), control.id));
        if candidate.is_some() && candidate == self.focus.cancelled_field {
            return;
        }
        self.focus.cancelled_field.take_if(|(cancelled, _)| scope.contains(cancelled));
        let Some(control) = control else { return };
        // A closed launcher can retain its tree and focus id without a `leave`; require its live
        // `wl_surface` or every turn would arm then prune the same field.
        if !self.surface_is_live(&control.surface_id) {
            return;
        }
        // A panel just set to "none" (by an Escape's `on_cancel`, say) holds the keyboard until its
        // `leave`; arming now would refocus a field that is giving the keys up.
        if self.surfaces.iter().any(|s| {
            scope.first() == Some(&s.surface_id)
                && matches!(&s.role, TrackedRole::Panel { spec, .. }
                    if spec.keyboard_interactivity == node::KeyboardInteractivity::None)
        }) {
            return;
        }
        if control.kind != ControlKind::Plain {
            // Once per appearance or keyboard enter: a control the user left must not pull focus back.
            let nothing_focused = self.focus.control.is_none();
            if should_arm_control(&mut self.focus.armed_control, &control, nothing_focused) {
                self.focus_control(Some(control));
            }
            return;
        }
        if self.focus.left_autofocus.take().is_some_and(|left| Some(left) == candidate) {
            self.focus_control(Some(control));
            return;
        }
        let (surface_id, id) = (control.surface_id.clone(), control.id);
        let seed = super::plain::initial_text_of(self.client.scene().surface(&surface_id), id, self.client.lua());
        debug!("{surface_id}'s `autofocus` textfield takes the keyboard");
        // Autofocus starts from the seed, so a parked draft must not come back.
        self.focus.parked_drafts.remove(&(surface_id.clone(), id));
        self.focus_control(Some(control));
        self.set_draft(&surface_id, id, &seed);
        let opened = self.focus.text_field.as_ref().and_then(|field| field.callbacks.on_change.clone());
        if let Some(on_change) = opened {
            let text = self.focus.text_field.as_ref().map(|field| field.buffer.clone()).unwrap_or_default();
            call_logged(&on_change, text, format_args!("{surface_id}: on_change"));
        }
    }

    /// Arm a newly appearing `autofocus` field or control under existing focus (ADR-0112), unless a plain
    /// field is typing, or a press just stopped that same field or one it was left for. A different field is
    /// new; masked focus wins as on `enter`.
    pub(in crate::wayland) fn arm_autofocus_if_unfocused(&mut self, scope: &[String]) {
        if self.focus.secure_claims_keys() || self.focus.keyboard.is_none() {
            return;
        }
        self.prune_text_field_focus();
        let typing = self.focus.text_field.as_ref().is_some_and(|field| field.typing);
        if typing && self.focus.left_autofocus.is_none() {
            return;
        }
        let candidate = autofocus_in_scope(&self.scoped_trees(scope));
        self.focus.left_autofocus.take_if(|(at, id)| {
            !candidate.as_ref().is_some_and(|control| control.surface_id == *at && control.id == *id)
        });
        if let Some(field) = self.focus.text_field.as_ref() {
            let same_field = matches!(
                candidate,
                Some(control) if control.kind == ControlKind::Plain && control.id == field.id
            );
            if typing || same_field || self.focus.left_autofocus.is_some() {
                return;
            }
        }
        self.arm_autofocus(scope);
    }

    /// `keyboard_interactivity` turned on, which need not bring an `enter` (`on_demand` may wait for a
    /// click): arm the surface's `autofocus` as `enter` would, keeping a control's focus or a draft
    /// still typing there (#120).
    pub(in crate::wayland) fn arm_autofocus_on_interactivity(&mut self, surface_id: &str) {
        let scope = self.scope_of(surface_id);
        self.focus.cancelled_field.take_if(|(cancelled, _)| scope.contains(cancelled));
        self.focus.left_autofocus.take_if(|(left, _)| scope.contains(left));
        let typing = self.focus.text_field.as_ref().is_some_and(|f| f.typing && scope.contains(&f.surface_id));
        if should_arm_autofocus(self.focus.secure_claims_keys(), typing, self.focus.control.as_ref()) {
            self.arm_autofocus(&scope);
        }
        if self.focus.keyboard.is_none() && self.focus.control.as_ref().is_some_and(|c| scope.contains(&c.surface_id)) {
            self.focus.awaiting_keyboard = Some(surface_id.to_string());
        }
    }

    pub(in crate::wayland) fn restore_typing_control_on_enter(&mut self, scope: &[String]) -> bool {
        let held = self.focus.text_field.as_ref();
        let live = held.is_some_and(|field| self.surface_is_live(&field.surface_id));
        let root = held.and_then(|field| self.client.scene().surface(&field.surface_id));
        let Some(control) = retained_typing_control(held, scope, live, root) else { return false };
        self.set_control_focus(Some(control));
        true
    }

    pub(in crate::wayland) fn outline_control(&self, surface_id: &str) -> Option<layout::scene::NodeId> {
        let in_scope = self.keyboard_focus_scope().iter().any(|scoped| scoped == surface_id);
        outline(self.focus.control.as_ref(), self.focus.visible, surface_id, in_scope)
    }

    pub(in crate::wayland::input) fn secure_field_takes_keys(&self) -> bool {
        secure_focus_accepts_keys(self.focus.control.as_ref(), self.focus.secure.as_deref())
    }
    /// Focus `control`: a masked field through its secure target, anything else as a control.
    fn take_control(&mut self, Control { focus, masked }: Control) {
        if let Some(target) = masked {
            // As a press does: the plain field left behind stops typing.
            self.focus_text_field(None);
            self.focus_secure_submit(Some(FocusedField { surface_id: focus.surface_id.clone(), id: focus.id, target }));
            self.set_control_focus(Some(focus));
        } else {
            if focus.kind == ControlKind::Plain {
                self.focus_secure_submit(None);
            }
            self.focus_control(Some(focus));
        }
    }

    /// Whether `surface_id` or a popup shown under it shows a `secure_submit` field, disabled or not.
    pub(in crate::wayland::input) fn shows_secure_field_under(&self, surface_id: &str) -> bool {
        let scope = self.scope_of(surface_id);
        self.scoped_trees(&scope).iter().any(|(_, tree)| layout::secure_submit::shows_secure_submit(tree))
    }

    fn scoped_controls(&self, scope: &[String]) -> Vec<Control> {
        let mut result = Vec::new();
        for surface_id in scope {
            if let Some(tree) = self.client.scene().surface(surface_id) {
                controls(surface_id, tree, &mut result);
            }
        }
        result
    }

    /// Runs `inject`, then puts back any focus it moved off another surface: an injected event may
    /// focus what it lands on, never take focus from where the real keyboard is.
    pub(in crate::wayland::input) fn keeping_foreign_focus<T>(
        &mut self,
        surface_id: &str,
        inject: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = (self.focus.control.clone(), self.focus.text_field.clone(), self.focus.secure.as_deref().cloned());
        let visible = self.focus.visible;
        let result = inject(self);
        let taken = |saved: Option<&str>, now: Option<&str>| focus_taken(saved, now, surface_id);
        if taken(saved.0.as_ref().map(|c| &*c.surface_id), self.focus.control.as_ref().map(|c| &*c.surface_id))
            && saved.0 != self.focus.control
        {
            self.set_control_focus(saved.0);
            self.set_focus_visible(visible);
        }
        let text_state = |f: &FocusedTextField| (f.surface_id.clone(), f.id, f.selection, f.typing, f.buffer.len());
        if taken(saved.1.as_ref().map(|f| &*f.surface_id), self.focus.text_field.as_ref().map(|f| &*f.surface_id))
            && saved.1.as_ref().map(text_state) != self.focus.text_field.as_ref().map(text_state)
        {
            self.focus_text_field(saved.1);
        }
        if taken(saved.2.as_ref().map(|f| &*f.surface_id), self.focus.secure.as_ref().map(|f| &*f.surface_id))
            && saved.2.as_ref() != self.focus.secure.as_deref()
        {
            self.focus_secure_submit(saved.2);
        }
        result
    }

    pub(in crate::wayland) fn prune_control_focus(&mut self) {
        let Some(focused) = self.focus.control.as_ref() else { return };
        // An autofocus armed by `keyboard_interactivity` keeps its own scope until `enter` (#130).
        // ponytail: only `enter`, `keyboard_interactivity` returning to "none" or the panel's destroy
        // ends the hold, so on a panel the flip does not remap (#132), clicking
        // into another app leaves `focused()` true. Upgrade: end it on a click outside the shell, which
        // no event reports to a client that never held the keyboard (`workspaces.active_client` stays
        // put when the click lands on the app focused before the panel opened).
        let scope = match (&self.focus.keyboard, &self.focus.awaiting_keyboard) {
            (None, Some(armed)) => self.scope_of(armed),
            _ => self.keyboard_focus_scope(),
        };
        let kept = scope.contains(&focused.surface_id)
            && self
                .client
                .scene()
                .surface(&focused.surface_id)
                .and_then(|tree| find(tree, focused.id))
                .is_some_and(|(node, _)| control_kind(node).is_some_and(|(kind, _)| kind == focused.kind));
        if !kept {
            self.set_control_focus(None);
        }
    }

    pub(in crate::wayland) fn set_control_focus(&mut self, next: Option<FocusedControl>) {
        if self.focus.control == next {
            return;
        }
        if let Some(old) = self.focus.control.as_ref().map(|old| old.surface_id.clone()) {
            self.mark_field_input_changed(&old);
        }
        if let Some(new) = next.as_ref().map(|new| new.surface_id.clone()) {
            self.mark_field_input_changed(&new);
        }
        self.focus.control = next;
        self.focus.visible = false;
        self.sync_focused();
    }

    /// Repaints only on a flip.
    pub(in crate::wayland) fn set_focus_visible(&mut self, visible: bool) {
        if self.focus.visible == visible {
            return;
        }
        self.focus.visible = visible;
        if let Some(surface_id) = self.focus.control.as_ref().map(|focus| focus.surface_id.clone()) {
            self.mark_field_input_changed(&surface_id);
        }
        self.sync_focused();
    }

    /// Writes every `focused` and `focus_visible` signal from the current control focus, the latter
    /// from the node the engine outlines; values that did not move dirty nothing.
    pub(in crate::wayland) fn sync_focused(&self) {
        if !crate::lua::signal::any_focused_registered(self.client.lua()) {
            return;
        }
        for surface in &self.surfaces {
            let Some(tree) = self.client.scene().surface(&surface.surface_id) else { continue };
            let focus = self.focus.control.as_ref().filter(|focus| focus.surface_id == surface.surface_id);
            let outlined = self.outline_control(&surface.surface_id);
            let writes = [
                layout::hover::focused_writes(tree, focus.map(|focus| focus.id), |node| {
                    common::focused.read(&node.properties).ok().flatten()
                }),
                layout::hover::focused_writes(tree, outlined, |node| {
                    common::focus_visible.read(&node.properties).ok().flatten()
                }),
            ];
            for (signal, on) in writes.into_iter().flatten() {
                if let Some(handle) = signal.focused_handle() {
                    handle.set_changed(Value::Boolean(on));
                }
            }
        }
    }

    pub(in crate::wayland) fn focus_control(&mut self, next: Option<FocusedControl>) {
        // A plain field that stopped typing (a press elsewhere) is still `focus.control`; re-focusing resumes it.
        let resuming = next.as_ref().is_some_and(|next| next.kind == ControlKind::Plain)
            && !self.focus.text_field.as_ref().is_some_and(|field| field.typing);
        if self.focus.control == next && !resuming {
            return;
        }
        if let Some(field) = self.focus.text_field.as_mut() {
            field.typing = false;
            field.history.clear();
        }
        self.invalidate_text_input_focus();
        self.mark_focused_text_field_changed();
        self.set_control_focus(next.clone());
        if let Some(next) = next {
            let target = self
                .client
                .scene()
                .surface(&next.surface_id)
                .and_then(|root| find(root, next.id))
                .and_then(|(node, _)| focused_field(&[node]));
            if let Some(target @ FieldTarget::Plain { .. }) = target {
                self.focus_text_field(Some(plain::requested_focus(
                    next.surface_id.clone(),
                    target,
                    self.focus.text_field.as_ref(),
                )));
            }
        }
    }

    fn activate_control(&mut self, focus: &FocusedControl) {
        let Some((node, rect)) = self.client.scene().surface(&focus.surface_id).and_then(|root| find(root, focus.id))
        else {
            return;
        };
        let on_click = pointer::on_click.read(&node.properties).ok().flatten();
        let submit = pointer::submits_secure.read(&node.properties).is_ok_and(|yes| yes);
        if submit {
            self.prune_secure_focus();
            self.finish_secure_submit();
        }
        if let Some(on_click) = on_click {
            // No pointer: report the node's centre, node-local like a click.
            self.fire_on_click(&focus.surface_id, rect, "left", centre(rect), &on_click, true);
        }
    }

    pub(in crate::wayland) fn accessibility_action(&mut self, surface_id: &str, raw_id: u64, click: bool) {
        let id = layout::scene::NodeId::from_raw(raw_id);
        let list = self.scoped_controls(&[surface_id.to_owned()]);
        let Some(control) = list.into_iter().find(|control| control.focus.id == id) else {
            return;
        };
        // Focus outside the keyboard scope would be pruned before a key could use it, so a bar
        // button there is only clicked, while the keyboard stays where it is.
        if self.keyboard_focus_scope().iter().any(|scoped| scoped == surface_id) {
            self.take_control(control.clone());
            self.set_focus_visible(true);
        }
        if click && control.focus.kind == ControlKind::Button {
            // AT-SPI supplies no Wayland serial. An unrelated pointer press in this turn cannot
            // authorize a popup opened by this action.
            self.input_serial = None;
            self.activate_control(&control.focus);
        }
    }

    /// Whether `event` is a Tab, either way, and no chord.
    pub(super) fn is_plain_tab(&self, event: &KeyEvent) -> bool {
        !self.held.chords() && matches!(event.keysym, Keysym::Tab | Keysym::KP_Tab | Keysym::ISO_Left_Tab)
    }

    /// Tab moves control focus; whether it did, else the key goes on to the field or `on_key`.
    pub(in crate::wayland) fn apply_tab_key(&mut self, event: &KeyEvent) -> bool {
        let backwards = event.keysym == Keysym::ISO_Left_Tab || (event.keysym == Keysym::Tab && self.held.shift);
        if self.is_plain_tab(event) {
            let list = self.scoped_controls(&self.keyboard_focus_scope());
            let current = self
                .focus
                .control
                .as_ref()
                .and_then(|focus| list.iter().position(|control| &control.focus == focus))
                .or_else(|| {
                    self.focus.secure.as_ref().and_then(|field| {
                        list.iter().position(|control| {
                            control.focus.surface_id == field.surface_id
                                && control.focus.id == field.id
                                && control.masked.as_ref().is_some_and(|target| field.target.matches_declared(target))
                        })
                    })
                });
            let tabbed =
                dispatch_tab(&list, current.map(|index| &list[index].focus), backwards, |next| self.take_control(next));
            if tabbed.is_some() {
                self.set_focus_visible(true);
            }
            return tabbed == Some(true);
        }
        false
    }

    /// Enter or Space on a focused button.
    pub(in crate::wayland) fn apply_activation(&mut self, event: &KeyEvent, repeat: bool, serial: Option<u32>) -> bool {
        if self.held.ctrl {
            return false;
        }
        let Some(focused) = self.focus.control.clone() else { return false };
        let eligible = focused.kind == ControlKind::Button && self.keyboard_focus_scope().contains(&focused.surface_id);
        if !eligible {
            return false;
        }
        dispatch_activation(&focused, event.keysym, repeat, serial, |armed| {
            if let Some(armed) = armed {
                self.input_serial = Some(armed);
            }
            self.activate_control(&focused);
        })
    }
}

/// Whether an injection aimed at `injected` moved focus off another surface: the saved focus sat
/// elsewhere and what is held now is not something the injection itself focused.
fn focus_taken(saved: Option<&str>, now: Option<&str>, injected: &str) -> bool {
    saved.is_some_and(|saved| saved != injected) && now != Some(injected)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::wayland::input::keyboard::tests::{
        button, plain_textfield, secure_submit_table, textfield, tree_with, with_property,
    };
    use crate::wayland::input::tests::hit_node;

    fn autofocus_textfield(lua: &Lua) -> layout::ResolvedNode {
        with_property(plain_textfield(lua), "autofocus", Value::Boolean(true))
    }

    /// ADR-0112: the control the keyboard is handed to unasked. With two the first in document order
    /// does, since two search boxes on one surface is a mistake to pick through, not a secret to refuse.
    #[test]
    fn the_first_autofocus_field_or_control_in_the_scope_is_the_one_armed() {
        let lua = Lua::new();
        let on = || Value::Boolean(true);
        let first = autofocus_textfield(&lua);
        let first_id = first.id;
        let tree = tree_with(&lua, vec![plain_textfield(&lua), first, autofocus_textfield(&lua)]);
        let found = autofocus_in_scope(&[("launcher@eDP-1", &tree)]).expect("armed");
        assert_eq!((found.surface_id.as_str(), found.id), ("launcher@eDP-1", first_id));
        assert_eq!(found.kind, ControlKind::Plain);

        let control = with_property(button(&lua), "autofocus", on());
        let control_id = control.id;
        let tree = tree_with(&lua, vec![control, autofocus_textfield(&lua)]);
        let found = autofocus_in_scope(&[("dialog@TEST", &tree)]).expect("armed");
        assert_eq!((found.id, found.kind), (control_id, ControlKind::Button));

        // Hidden, masked, callback-less, disabled, zero-size, or unnamed: never candidates, whatever they say.
        let mut hidden = autofocus_textfield(&lua);
        hidden.visible = false;
        let masked = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        let masked = with_property(masked, "autofocus", on());
        let key = || Value::Function(lua.create_function(|_, ()| Ok(())).unwrap());
        let name = || Value::String(lua.create_string("Field").unwrap());
        let masked = with_property(with_property(masked, "on_key", key()), "accessible_name", name());
        let mute = with_property(with_property(textfield(&lua, None), "on_key", key()), "accessible_name", name());
        let mute = with_property(mute, "autofocus", on());
        let disabled = with_property(autofocus_textfield(&lua), "disabled", on());
        let disabled = with_property(with_property(disabled, "on_key", key()), "accessible_name", name());
        let mut flat = with_property(button(&lua), "autofocus", on());
        flat.rect.width = 0.0;
        let unnamed = with_property(hit_node(&lua, "rect", (0.0, 0.0, 9.0, 9.0), false), "autofocus", on());
        let none = tree_with(&lua, vec![hidden, masked, mute, disabled, flat, unnamed, plain_textfield(&lua)]);
        assert!(autofocus_in_scope(&[("launcher@eDP-1", &none)]).is_none());
    }

    #[test]
    fn escape_goes_to_the_innermost_popup_declaring_on_escape_else_the_surface() {
        let lua = Lua::new();
        let with = |declares: bool| {
            let node = hit_node(&lua, "panel", (0.0, 0.0, 10.0, 10.0), false);
            if !declares {
                return node;
            }
            with_property(node, "on_escape", Value::Function(lua.create_function(|_, ()| Ok(())).unwrap()))
        };
        let (bar, inner, outer, tip) = (with(true), with(true), with(true), with(false));
        fn id<'a>(trees: &[(&'a str, &layout::ResolvedNode)]) -> Option<&'a str> {
            escape_handler(trees).map(|(id, _)| id)
        }
        // `shown_popups_under` lists a popup's own popups before it.
        assert_eq!(id(&[("bar", &bar), ("inner", &inner), ("outer", &outer)]), Some("inner"));
        assert_eq!(id(&[("bar", &bar), ("inner", &tip), ("outer", &outer)]), Some("outer"));
        assert_eq!(id(&[("bar", &bar), ("tip", &tip)]), Some("bar"));
        assert!(id(&[("tip", &tip)]).is_none());
        assert!(id(&[]).is_none(), "no keyboard focus, no scope");
    }

    #[test]
    fn a_field_keeps_escape_only_while_it_has_something_to_do() {
        // (repeat, ctrl, plain, secure, reaches the surface)
        let cases = [
            (false, false, None, None, true),
            (true, false, None, None, false),
            (false, true, None, None, false),
            (false, false, Some((true, false, false)), None, false),
            (false, false, Some((false, true, false)), None, false),
            (false, false, Some((false, false, true)), None, false),
            (false, false, Some((false, false, false)), None, true),
            (false, false, None, Some((true, false)), false),
            (false, false, None, Some((false, true)), false),
            (false, false, None, Some((false, false)), true),
        ];
        for (repeat, ctrl, plain, secure, want) in cases {
            assert_eq!(surface_gets_escape(repeat, ctrl, plain, secure), want, "{repeat} {ctrl} {plain:?} {secure:?}");
        }
    }

    #[test]
    fn document_order_skips_hidden_leaving_unnamed_disabled_and_zero_sized_controls() {
        let lua = Lua::new();
        let a = button(&lua);
        let mut hidden = button(&lua);
        hidden.visible = false;
        let mut leaving = button(&lua);
        leaving.leaving = true;
        let unnamed = hit_node(&lua, "rect", (0.0, 0.0, 30.0, 20.0), true);
        let disabled = with_property(plain_textfield(&lua), "disabled", Value::Boolean(true));
        let mut zero = button(&lua);
        zero.rect.width = 0.0;
        let b = button(&lua);
        let ids = [a.id, b.id];
        let mut root = hit_node(&lua, "column", (0.0, 0.0, 200.0, 40.0), false);
        root.children = vec![a, hidden, leaving, unnamed, disabled, zero, b];
        let mut found = Vec::new();
        controls("panel@TEST", &root, &mut found);
        assert_eq!(found.iter().map(|control| control.focus.id).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn tab_focuses_a_lone_button_keeps_it_on_the_sole_one_and_cycles_across_fields_and_buttons() {
        let lua = Lua::new();
        let button = button(&lua);
        let mut list = Vec::new();
        controls("panel@TEST", &button, &mut list);
        let mut focused = None;
        assert_eq!(dispatch_tab(&list, None, false, |control| focused = Some(control.focus)), Some(true));
        assert_eq!(focused.as_ref().map(|focus| focus.id), Some(button.id));

        let sole = Some(list[0].focus.clone());
        for backwards in [false, true] {
            assert_eq!(
                dispatch_tab(&list, sole.as_ref(), backwards, |_| panic!("nothing moves")),
                Some(false),
                "no move, yet Tab still shows the outline"
            );
        }

        let field = plain_textfield(&lua);
        let mut root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 30.0), false);
        root.children = vec![field, button];
        list.clear();
        controls("panel@TEST", &root, &mut list);
        focused = Some(list[0].focus.clone());
        let current = focused.clone();
        assert_eq!(dispatch_tab(&list, current.as_ref(), false, |control| focused = Some(control.focus)), Some(true));
        assert_eq!(focused, Some(list[1].focus.clone()));
        let current = focused.clone();
        assert_eq!(dispatch_tab(&list, current.as_ref(), false, |control| focused = Some(control.focus)), Some(true));
        assert_eq!(focused, Some(list[0].focus.clone()), "Tab wraps to the first field");
        let current = focused.clone();
        assert_eq!(dispatch_tab(&list, current.as_ref(), true, |control| focused = Some(control.focus)), Some(true));
        assert_eq!(focused, Some(list[1].focus.clone()), "Shift+Tab wraps backward");

        list.truncate(1);
        assert_eq!(dispatch_tab(&list, None, false, |_| ()), Some(true), "an unfocused lone field takes focus");
        let current = Some(list[0].focus.clone());
        assert_eq!(
            dispatch_tab(&list, current.as_ref(), false, |_| panic!("the focused lone field keeps Tab")),
            Some(false)
        );
    }

    /// A surface Tab leaves has nothing focused to draw, which alone reads as unchanged since its last paint.
    #[test]
    fn tab_to_another_surface_repaints_the_one_it_left() {
        let mut wire = crate::wayland::test_support::Wire::new(
            r#"local function field() return textfield { width = 80, height = 20, on_change = function() end } end
            local function under(id, parent) return popup { id = id, parent = parent, visible = true, grab = false,
                anchor_rect = { x = 0, y = 0, width = 10, height = 10 }, width = 90, height = 30, child = field() } end
            return { window { id = "win", child = field() }, under("outer", "win"), under("inner", "outer") }"#,
        );
        let app = &mut wire.app;
        app.focus.keyboard = Some("win".into());
        let tab = crate::wayland::input::keyboard::tests::key(Keysym::Tab, None);
        app.apply_key(&tab, false, None);
        for _ in 0..3 {
            app.surfaces.iter_mut().for_each(|surface| surface.dirty = false); // As a paint leaves it.
            let left = app.focus.control.clone().unwrap().surface_id;
            app.apply_key(&tab, false, None);
            assert_ne!(app.focus.control.as_ref().unwrap().surface_id, left);
            let surface = app.surfaces.iter().find(|surface| surface.surface_id == left).unwrap();
            assert!(surface.dirty, "{left} still shows the caret and focus ring it had");
        }
    }

    /// Tab finds a focused polkit field by its node although focus stamped the request id.
    #[test]
    fn tab_from_a_stamped_polkit_field_moves_on_from_that_field() {
        let field = r#"textfield { width = 100, height = 20,
            secure_submit = { capability = "polkit", action = "authenticate" } }"#;
        let (mut app, _dir) = App::test_app(&format!(
            r#"return panel {{ id = "prompt", layer = "top", output = "active", width = 200, height = 80,
                child = column {{ children = {{ {field}, {field} }} }} }}"#
        ));
        app.focus.keyboard = Some("prompt".to_string());
        app.client.request_ids.insert(shared::Capability::Polkit, "1".to_string());
        let list = app.scoped_controls(&app.keyboard_focus_scope());
        let [first, last] = &list[..] else { panic!("two fields") };
        let (first_id, last) = (first.focus.id, last.clone());
        app.focus_secure_submit(Some(FocusedField {
            surface_id: last.focus.surface_id,
            id: last.focus.id,
            target: last.masked.unwrap(),
        }));
        assert!(app.apply_tab_key(&super::super::tests::key(Keysym::Tab, Some("\t"))));
        let focus = app.focus.secure.as_deref().unwrap();
        assert_eq!((focus.id, focus.target.name.as_deref()), (first_id, Some("1")));
    }

    #[test]
    fn reenter_restores_control_focus_from_a_retained_typing_draft() {
        let lua = Lua::new();
        let field = plain_textfield(&lua);
        let id = field.id;
        let target = focused_field(&[&field]).unwrap();
        let mut held = super::plain::requested_focus("panel@TEST".into(), target, None);
        held.buffer = "draft".into();
        let mut root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 30.0), false);
        root.children.push(field);
        let scope = vec!["panel@TEST".to_string()];

        assert_eq!(
            retained_typing_control(Some(&held), &scope, true, Some(&root)),
            Some(FocusedControl { surface_id: "panel@TEST".into(), id, kind: ControlKind::Plain })
        );
        assert_eq!(held.buffer, "draft", "reentry keeps the draft");
        let button = FocusedControl {
            surface_id: "panel@TEST".into(),
            id: layout::scene::NodeId::test(999),
            kind: ControlKind::Button,
        };
        assert!(!should_arm_autofocus(false, false, Some(&button)), "Enter after a button press keeps its focus");
        assert!(!should_arm_autofocus(false, true, None), "the restored draft keeps focus");
        assert!(should_arm_autofocus(false, false, None), "an empty scope admits autofocus");
        assert!(retained_typing_control(Some(&held), &[], true, Some(&root)).is_none());
        assert!(retained_typing_control(Some(&held), &scope, false, Some(&root)).is_none());
        root.children[0].visible = false;
        assert!(retained_typing_control(Some(&held), &scope, true, Some(&root)).is_none());
    }

    #[test]
    fn enter_and_space_activate_once_per_press() {
        let focused = FocusedControl {
            surface_id: "popup@TEST".into(),
            id: layout::scene::NodeId::test(7),
            kind: ControlKind::Button,
        };
        let (mut armed, mut activations) = (None, 0);
        for key in [Keysym::Return, Keysym::KP_Enter, Keysym::space] {
            assert!(dispatch_activation(&focused, key, false, Some(41), |serial| {
                armed = serial;
                activations += 1;
            }));
            assert!(dispatch_activation(&focused, key, true, Some(41), |_| panic!("repeat activated")));
        }
        assert_eq!(activations, 3);
        assert_eq!(
            armed,
            Some(super::super::super::pointer::ArmedSerial { serial: 41, instance_id: "popup@TEST".into() })
        );
        assert!(!dispatch_activation(&focused, Keysym::Escape, false, Some(41), |_| panic!("Escape activated")));
        assert!(dispatch_activation(&focused, Keysym::space, false, None, |serial| assert_eq!(serial, None)));
    }

    #[test]
    fn button_focus_blocks_secure_edits_but_keeps_the_submit_buffer() {
        let lua = Lua::new();
        let secure = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        let second = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        let button = button(&lua);
        let field = FocusedField {
            surface_id: "lock@TEST".into(),
            id: secure.id,
            target: node::SecureSubmitTarget { action: shared::SecureAction::LockAuthenticate, name: None },
        };
        let mut root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 30.0), false);
        root.children = vec![secure, second, button];
        let field_control =
            FocusedControl { surface_id: field.surface_id.clone(), id: root.children[0].id, kind: ControlKind::Masked };
        let second_control =
            FocusedControl { surface_id: field.surface_id.clone(), id: root.children[1].id, kind: ControlKind::Masked };
        let button_control =
            FocusedControl { surface_id: field.surface_id.clone(), id: root.children[2].id, kind: ControlKind::Button };
        assert!(secure_focus_accepts_keys(Some(&field_control), Some(&field)));
        assert!(!secure_focus_accepts_keys(Some(&second_control), Some(&field)));
        let second_field = FocusedField { id: second_control.id, ..field.clone() };
        assert!(secure_focus_accepts_keys(Some(&second_control), Some(&second_field)));
        assert!(!secure_focus_accepts_keys(Some(&button_control), Some(&field)));
        assert!(!secure_key_reaches_field(Some(&button_control), Some(&field), false));
        assert!(secure_key_reaches_field(Some(&button_control), Some(&field), true), "Escape still cancels");
        assert!(!secure_key_reaches_field(Some(&button_control), None, true));
        assert!(secure_focus_accepts_keys(None, Some(&field)), "sole secure field auto-arms");
        let mut held = Some(super::secure::SecureFocus::new(field.clone()));
        held.as_mut().unwrap().buffer.push_str("secret");
        super::secure::retarget_secure_submit(&mut held, Some(field));
        assert_eq!(held.as_ref().unwrap().buffer.expose_secret(), b"secret", "button focus keeps the pending submit");
        super::secure::retarget_secure_submit(&mut held, Some(second_field));
        assert!(
            held.unwrap().buffer.is_empty(),
            "a second node with the same target cannot inherit the first password"
        );
    }
}
