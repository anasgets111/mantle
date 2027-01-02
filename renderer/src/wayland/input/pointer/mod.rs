//! Pointer input: `on_click` (ADR-0050), `on_drag` and `on_wheel` (ADR-0116), drags in and out of the
//! shell, links, hover and the cursor.

use shared::warn;
use smithay_client_toolkit::seat::pointer::{BTN_BACK, BTN_EXTRA, BTN_FORWARD, BTN_SIDE};

use super::keyboard::{FieldTarget, Span, Unit, extend_by_unit, unit_range};
use super::*;
use crate::layout::node::fields::pointer;
use crate::layout::node::prop::Keyword;
use crate::lua::call_logged;
use crate::lua::marshal::{local_pointer_table, modifiers_table, rect_table};

mod callbacks;
mod drag;
mod drag_out;
mod drop;
mod position;
mod press;
mod target;
mod touch;
mod wheel;
pub(in crate::wayland) use touch::Finger;
pub(in crate::wayland) use wheel::Fingers;

pub(in crate::wayland::input) use callbacks::call_on_click;
use callbacks::call_on_drag;
use drag::Motion;
pub(in crate::wayland::input) use drag_out::DragResult;
pub(in crate::wayland) use drag_out::{ArmedDragOut, DragOut};
pub(in crate::wayland) use drop::{DragOver, PendingDrop};
pub(in crate::wayland) use press::{ArmedClick, ArmedSerial, Click, ClickedNode, LastClick};
use press::{double_click, press_chooses_focus, release_completes_click};
use target::{PressTarget, drag_local, wheel_target};

/// Left press on a node with `on_drag`, held until release (ADR-0116 decision 1). Motion calls it
/// wherever the pointer goes; config clamping keeps a slider pinned at its end.
pub(in crate::wayland) struct ActiveDrag {
    instance_id: String,
    target: PressTarget,
    motion: Motion,
    /// The newest motion `on_drag` has not heard. `pointer` is measured in the node's laid-out box, so
    /// a handler that adds movement up would count the same pixels again on each one before a pass.
    moved: Option<(f64, f64)>,
    /// The handler ran since [`App::end_drag_batch`], so the layout may be behind what it moved.
    called: bool,
}

/// Lua name for an evdev button, or `None` when this engine ignores it. Use strings, not raw 273 or
/// normalized 1/2/3, matching other categorical values. Mice send their thumb buttons as
/// `BTN_SIDE`/`BTN_EXTRA` and some send `BTN_BACK`/`BTN_FORWARD`, so each pair is one name. `None`
/// means no arm or release: exposing `BTN_TASK` as `"other"` would make it indistinguishable from
/// the rest and could run a left handler.
fn pointer_button_name(code: u32) -> Option<&'static str> {
    match code {
        BTN_LEFT => Some(MouseButton::Left),
        BTN_RIGHT => Some(MouseButton::Right),
        BTN_MIDDLE => Some(MouseButton::Middle),
        BTN_SIDE | BTN_BACK => Some(MouseButton::Back),
        BTN_EXTRA | BTN_FORWARD => Some(MouseButton::Forward),
        _ => None,
    }
    .map(Keyword::name)
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for (at, event) in events.iter().enumerate() {
            // `wl_pointer` is per seat; an event may name a surface destroyed by `visible` or
            // output change.
            let Some(index) = self.index_of_surface(&event.surface) else {
                continue;
            };
            self.mouse_event(index, event.position, &event.kind, false);
            let moves = |kind: &PointerEventKind| {
                !matches!(
                    kind,
                    PointerEventKind::Press { .. } | PointerEventKind::Release { .. } | PointerEventKind::Axis { .. }
                )
            };
            // A later move on the same surface in this batch supersedes this one's position.
            let superseded = events
                .get(at + 1..)
                .is_some_and(|rest| rest.iter().any(|next| next.surface == event.surface && moves(&next.kind)));
            if moves(&event.kind) && !superseded {
                self.sync_pointer(index);
            }
        }
    }
}

impl App {
    /// A mouse's event, or `mantle input`'s: a press ends what a finger holds.
    pub(in crate::wayland::input) fn mouse_event(
        &mut self,
        index: usize,
        position: (f64, f64),
        kind: &PointerEventKind,
        injected: bool,
    ) {
        match kind {
            PointerEventKind::Press { .. } => self.finger_cancel(),
            // Of a press that landed before the finger, which ended it.
            PointerEventKind::Release { .. } if self.finger_presses() => return,
            _ => {}
        }
        self.pointer_event(index, position, kind, injected);
    }

    /// One pointer event on surface `index`: the path real `wl_pointer` events, fingers and `mantle input`
    /// share. An `injected` press carries no compositor serial, so it arms none and a popup grab or
    /// window move that wants one is refused.
    pub(in crate::wayland::input) fn pointer_event(
        &mut self,
        index: usize,
        position: (f64, f64),
        kind: &PointerEventKind,
        injected: bool,
    ) {
        if !matches!(kind, PointerEventKind::Motion { .. }) {
            self.deliver_drag_move();
        }
        match *kind {
            // Named buttons only (ADR-0050 second amendment); other codes cannot arm or fire a
            // config handler.
            PointerEventKind::Press { button, serial, time } => {
                if pointer_button_name(button).is_none() {
                    return;
                }
                let instance_id = self.surfaces[index].surface_id.clone();
                // ADR-0049 amendment: this turn's re-resolve consumes it; `run` clears it at
                // turn end. Both click edges arm it (see [`ArmedSerial`]).
                // An injected press has no serial; clearing a stale one keeps it from authorizing a
                // popup grab or window move.
                self.input_serial = (!injected).then(|| ArmedSerial { serial, instance_id: instance_id.clone() });
                // ADR-0051 amendment: preserve the "user asked again" stamp past disarm.
                self.pointer_input_count += 1;
                if button == BTN_LEFT && !injected {
                    self.release_drag_out();
                }
                // The press still reaches its target, as the compositor's own outside click does,
                // unless it lands in a dismissed popup's anchor on its parent: that is the opener,
                // and a click there toggling the popup would reopen it at once.
                let point = crate::geometry::LogicalPoint::from_position(position);
                let dismissed = self.dismiss_grabs_outside(index, format_args!("a press on {instance_id}"));
                if dismissed.iter().any(|(parent, anchor)| *parent == instance_id && anchor.contains(point)) {
                    self.armed = None;
                    self.armed_double = None;
                    if let Some(finger) = &mut self.finger {
                        finger.still = false;
                    }
                    return;
                }
                self.cancel_text_input_composition();
                self.stop_glide_under(index, position);
                let hit = self.hit_under(index, position);
                // Read before the call consumes `hit.field`; a held draft is still a plain
                // field (ADR-0108).
                let pressed_a_field = hit.field.is_some();
                let kind = match &hit.field {
                    Some(FieldTarget::Plain { .. }) => super::keyboard::ControlKind::Plain,
                    Some(FieldTarget::Masked { .. }) => super::keyboard::ControlKind::Masked,
                    None => super::keyboard::ControlKind::Button,
                };
                // Borrowed, not taken: the seams below compare what arrives against the focus
                // still held to decide whether to zeroize and what to repaint.
                let (masked, plain) = press_chooses_focus(
                    hit.field,
                    &instance_id,
                    hit.caret,
                    self.held.shift,
                    (button == BTN_LEFT).then(|| self.click_at(position)),
                    self.focus.secure.as_deref(),
                    self.focus.text_field.as_ref(),
                );
                // Reassign through the zeroizing transition seam.
                self.focus_secure_submit(masked);
                self.focus_text_field(plain);
                let next =
                    hit.control.map(|id| super::keyboard::FocusedControl { surface_id: instance_id.clone(), id, kind });
                if pressed_a_field {
                    self.set_control_focus(next);
                } else {
                    self.focus_control(next);
                }
                // A press on the control Tab already focused still hides the outline.
                self.set_focus_visible(false);
                // `hit` holds a field's own handlers only, so a reply box never activates its card;
                // a field's left press is caret and selection, so only the other buttons run them (ADR-0092).
                let runs = !pressed_a_field || button != BTN_LEFT;
                self.armed = hit.click.filter(|_| runs).map(|clickable| ArmedClick {
                    instance_id: instance_id.clone(),
                    rect: clickable.rect,
                    link: clickable.link,
                    button,
                });
                self.armed_double = hit.double.as_ref().filter(|_| runs).map(|target| ClickedNode {
                    instance_id: instance_id.clone(),
                    id: target.id,
                    button,
                });
                // Both press-time handlers run inside one window so `toplevel(id)` requests
                // queued by either are sent with this press's serial.
                crate::lua::toplevel::begin_press(self.client.lua(), position);
                if runs && let (Some(target), Some(name)) = (hit.press, pointer_button_name(button)) {
                    let (lua, held) = (self.client.lua(), self.modifiers_held());
                    crate::lua::focus::begin_callback(lua, &instance_id, false);
                    let outcome = call_on_click(lua, &target.handler, target.rect, name, target.at, held);
                    crate::lua::warn_raised(&target.handler, outcome, format_args!("{instance_id}: on_press"));
                    crate::lua::focus::end_callback(lua);
                }
                // Left `on_drag` holds until release (ADR-0116 decision 1); other buttons stay
                // free for clicks, and fields drag nothing just as they click nothing.
                if button == BTN_LEFT
                    && !pressed_a_field
                    && let Some(target) = hit.drag
                {
                    self.drag = Some(ActiveDrag {
                        instance_id: instance_id.clone(),
                        target,
                        motion: Motion::default(),
                        moved: None,
                        called: false,
                    });
                    self.fire_on_drag(&instance_id, position, DragPhase::Start, Some(time));
                }
                // An injected press has no serial to drag with, and a locked screen gives nothing away.
                if button == BTN_LEFT && !injected {
                    let locked = matches!(self.surfaces[index].role, crate::wayland::surface::TrackedRole::Lock { .. });
                    let target = hit.drag_out.filter(|_| !pressed_a_field && !locked);
                    self.transfer.drag_out_armed = target.map(|target| ArmedDragOut {
                        surface_id: instance_id.clone(),
                        serial,
                        at: position,
                        target,
                    });
                }
                if self.send_toplevel_requests() {
                    self.pointer_taken(position);
                }
            }
            PointerEventKind::Release { button, serial, time } => {
                let Some(name) = pointer_button_name(button) else {
                    return;
                };
                let instance_id = self.surfaces[index].surface_id.clone();
                // Clicks fire on release (ADR-0050 decision 2), so this serial arms a popup
                // opened by `on_click`.
                self.input_serial = (!injected).then(|| ArmedSerial { serial, instance_id: instance_id.clone() });
                self.pointer_input_count += 1;
                if button == BTN_LEFT && !injected {
                    self.release_drag_out();
                }
                // The pointer is up, so motion stops growing a selection (ADR-0236).
                if let Some(field) = self.focus.text_field.as_mut() {
                    field.selecting = false;
                }
                // Release does not change focus; drag-off must not un-focus a textfield. End
                // drag before click so a combined control commits before its click handler.
                if button == BTN_LEFT {
                    self.fire_on_drag(&instance_id, position, DragPhase::End, Some(time));
                }
                let hit = self.hit_under(index, position);
                // A field's own `submits_secure` never sends: a non-left click is no Enter.
                let submits = hit.field.is_none();
                // `on_double_click` has its own target, armed by its own press: a node and button, not a rect.
                let hit_double = hit.double;
                let completed = self.armed_double.take_if(|armed| armed.button == button).filter(|armed| {
                    armed.instance_id == instance_id && hit_double.as_ref().is_some_and(|target| target.id == armed.id)
                });
                let (doubles, last) = match completed {
                    Some(clicked) => double_click(self.last_click.as_ref(), (clicked, self.click_at(position))),
                    None => (false, None),
                };
                self.last_click = last;
                let hit = hit.click;
                let fires = release_completes_click(
                    self.armed.as_ref(),
                    &instance_id,
                    hit.as_ref().map(|clickable| (clickable.rect, clickable.link.as_deref())),
                    button,
                );
                // Clear before callback re-entry; only the matching button ends the slot: left, right,
                // left keeps the right press.
                self.armed.take_if(|armed| armed.button == button);
                if let Some(clickable) = hit.filter(|_| fires) {
                    match (clickable.link, clickable.handler) {
                        // Links take `href`, not the paragraph rect; a link has no `submits_secure`.
                        (Some(href), Some(handler)) => {
                            call_logged(&handler, href, format_args!("{instance_id}: on_link"));
                        }
                        (_, handler) => {
                            if clickable.submits_secure && submits {
                                self.prune_secure_focus();
                                self.finish_secure_submit();
                            }
                            if let Some(handler) = handler {
                                self.fire_on_click(&instance_id, clickable.rect, name, clickable.at, &handler, false);
                            }
                        }
                    }
                }
                if let Some(target) = hit_double.filter(|_| doubles) {
                    self.fire_on_click(&instance_id, target.rect, name, target.at, &target.handler, false);
                }
            }
            // Release will land elsewhere: cancel the armed click. `None` clears all hover
            // (ADR-0062), since no later Motion may arrive to close a tooltip.
            PointerEventKind::Leave { .. } => {
                if !injected {
                    self.drag_out_left();
                }
                // End held drag at the last position; no release reaches this surface.
                if let Some(&(_, position)) = self.pointer_at.as_ref().filter(|_| !self.finger_presses()) {
                    let instance_id = self.surfaces[index].surface_id.clone();
                    self.fire_on_drag(&instance_id, position, DragPhase::End, None);
                }
                self.forget_pointer();
                let tree = self.client.scene().surface(&self.surfaces[index].surface_id);
                sync_hover(&mut self.surfaces[index], self.client.lua(), tree, &[], true);
            }
            // Motion off the armed rect does not disarm; return and release still click. Enter
            // and Motion update hover and may fire `on_hover` on crossings.
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                let moved = match *kind {
                    PointerEventKind::Motion { time } => Some(time),
                    _ => None,
                };
                let instance_id = self.surfaces[index].surface_id.clone();
                // Fires before the write: no `on_drag` handler can read `pointer_at`.
                if let Some(time) = moved.filter(|_| !self.finger_presses()) {
                    if !injected {
                        self.retry_refused_drag_out();
                    }
                    if self.press_moved(index, position, time, injected) {
                        return;
                    }
                }
                self.pointer_at = Some((instance_id, position));
                // One lookup and one hit path serve both; `Scene::surface` lends its tree.
                let tree = self.client.scene().surface(&self.surfaces[index].surface_id);
                let point = crate::geometry::LogicalPoint::from_position(position);
                let path = tree.map(|tree| layout::hit::hit_path(tree, point)).unwrap_or_default();
                sync_hover(&mut self.surfaces[index], self.client.lua(), tree, &path, true);
                // Chosen while the tree is still borrowed, shown once that borrow has ended.
                let shape = layout::hit::cursor_under(&path, point, &self.shaping);
                // The real pointer's cursor is not an injected event's to set, now or in
                // `refresh_hover_after_layout`; the next real motion shows it again.
                if injected {
                    self.cursor_shown = None;
                } else {
                    self.show_cursor(shape);
                }
            }
            // Wheel (ADR-0069); use the event's own position. Finger scrolls coast on lift.
            PointerEventKind::Axis { time, horizontal, vertical, source } => {
                let moved = self.scroll_at(index, position, &horizontal, &vertical, source);
                self.coast_after_fingers(time, source, moved, horizontal.stop || vertical.stop);
            }
        }
    }

    /// What is pressed moved; `true` once it became a drag out.
    fn press_moved(&mut self, index: usize, position: (f64, f64), time: u32, injected: bool) -> bool {
        if !injected && self.try_drag_out(index, position) {
            return true;
        }
        let instance_id = self.surfaces[index].surface_id.clone();
        if let Some(drag) = self.drag.as_mut().filter(|drag| drag.instance_id == instance_id) {
            drag.motion.velocity(Some((time, position)));
            drag.moved = Some(position);
            if injected {
                self.deliver_drag_move();
            }
        }
        self.drag_selection(index, &instance_id, position);
        false
    }

    /// Calls `on_drag` with the motion that waits for it: before any event motion must not pass.
    pub(in crate::wayland::input) fn deliver_drag_move(&mut self) {
        let moved = self.drag.as_mut().and_then(|drag| Some((drag.instance_id.clone(), drag.moved.take()?)));
        if let Some((instance_id, position)) = moved {
            self.fire_on_drag(&instance_id, position, DragPhase::Move, None);
        }
    }

    /// After a turn's events and before its pass, which lays out what the handler moves.
    pub(in crate::wayland) fn end_drag_batch(&mut self) {
        self.deliver_drag_move();
        if let Some(drag) = &mut self.drag {
            drag.called = false;
        }
    }

    fn click_at(&self, at: (f64, f64)) -> Click {
        Click { when: std::time::Instant::now(), at, touch: self.finger_presses() }
    }

    /// Grow the focused field's selection to the pointer, keeping its anchor: a press inside a
    /// plain field that has since moved (ADR-0236). Off its own surface the drag does nothing,
    /// rather than reading a caret out of some other field the pointer crossed.
    fn drag_selection(&mut self, index: usize, instance_id: &str, position: (f64, f64)) {
        let selecting =
            self.focus.text_field.as_ref().is_some_and(|field| field.selecting && field.surface_id == instance_id);
        let Some((caret, upstream)) = selecting.then(|| self.hit_under(index, position).caret).flatten() else {
            return;
        };
        if let Some(field) = self.focus.text_field.as_mut()
            && let span = field.span.live(&field.buffer, field.selection)
            && let selection = extend_by_unit(&field.buffer, span, caret)
            && let upstream = (upstream && selection.1 == caret)
            && (selection, upstream) != (field.selection, field.upstream)
        {
            (field.selection, field.span, field.goal_x) = (selection, Span { produced: selection, ..span }, None);
            field.upstream = upstream;
            field.history.break_typing();
            self.text_input.note_other_change();
            self.mark_focused_text_field_changed();
            self.fit_focused_field();
        }
    }

    /// Fire one held drag edge for `instance_id` (ADR-0116 decision 1); `end` clears it before the
    /// callback so re-entry finds nothing held. Handler raises are logged and swallowed. `time` is the
    /// event's; an end without one (a leave, a closed surface, a compositor move) reports the last
    /// motion's velocity.
    fn fire_on_drag(&mut self, instance_id: &str, position: (f64, f64), phase: DragPhase, time: Option<u32>) {
        let called = self.drag.as_mut().filter(|drag| drag.instance_id == instance_id);
        // A second call in one turn: lay out what the first moved. The turn owes its own pass.
        if called.is_some_and(|drag| std::mem::replace(&mut drag.called, true)) && self.client.re_resolve_if_dirty() {
            self.client.mark_dirty();
        }
        let Some(drag) = self.drag.as_mut().filter(|drag| drag.instance_id == instance_id) else {
            return;
        };
        let velocity = drag.motion.velocity(time.map(|time| (time, position)));
        let point = crate::geometry::LogicalPoint::from_position(position);
        let (rect, local) = drag_local(self.client.scene().surface(instance_id), &mut drag.target, point);
        let handler = drag.target.handler.clone();
        if phase == DragPhase::End {
            self.drag = None;
        }
        let outcome = call_on_drag(self.client.lua(), &handler, rect, local, phase, self.modifiers_held(), velocity);
        crate::lua::warn_raised(&handler, outcome, format_args!("{instance_id}: on_drag"));
    }

    /// Set the cursor only when it changes; motion arrives per pixel and each `set_shape` would add
    /// compositor work. `Leave` clears the cache because the shape is bound to the next enter
    /// serial.
    fn show_cursor(&mut self, shape: cursor_icon::CursorIcon) {
        let Some(pointer) = self.pointer.as_ref() else {
            return;
        };
        if self.cursor_shown == Some(shape) {
            return;
        }
        if let Err(err) = pointer.set_cursor(&self.conn, shape) {
            warn!("could not set the cursor to {}: {err}", shape.name());
        }
        // Remember failure as shown; a missing themed cursor is reported once, not per pixel.
        self.cursor_shown = Some(shape);
    }

    /// Re-run hover writes and the cursor after layout moves rows under a stationary pointer, without `on_hover`
    /// (ADR-0112 amendment): the row that slid away stops reading hovered and the row now under
    /// the pointer starts, or stale tint follows the old row off the viewport. No user crossing
    /// occurred.
    pub(in crate::wayland) fn refresh_hover_after_layout(&mut self) {
        self.refresh_hover();
        self.client.settle_hover();
    }

    /// The same before the turn's pass, which reads what this writes, so nothing is owed for it.
    fn refresh_hover(&mut self) {
        let _layout = self.client.marking_from_layout();
        self.refresh_drag_after_layout();
        let Some((surface_id, position)) = &self.pointer_at else {
            return;
        };
        let Some(index) = self.surfaces.iter().position(|tracked| &tracked.surface_id == surface_id) else {
            return;
        };
        let tree = self.client.scene().surface(surface_id);
        let point = crate::geometry::LogicalPoint::from_position(*position);
        let path = tree.map(|tree| layout::hit::hit_path(tree, point)).unwrap_or_default();
        sync_hover(&mut self.surfaces[index], self.client.lua(), tree, &path, false);
        // A cursor was shown only for a real pointer that is still here.
        let shape = self.cursor_shown.map(|_| layout::hit::cursor_under(&path, point, &self.shaping));
        if let Some(shape) = shape {
            self.show_cursor(shape);
        }
        self.sync_pointer(index);
    }

    /// The compositor owns the pointer after a move, a resize or a drag out and may send no release, a
    /// finger is gone without one, or another device pressed: a held drag ends here and nothing stays
    /// armed. A finger's drag ends at rest, since nobody flicked it.
    fn pointer_taken(&mut self, position: (f64, f64)) {
        self.deliver_drag_move();
        let finger = self.finger.take();
        if let Some(drag) = &mut self.drag {
            if finger.is_some() {
                drag.motion = Motion::default();
            }
            let instance_id = drag.instance_id.clone();
            self.fire_on_drag(&instance_id, position, DragPhase::End, None);
        }
        self.armed = None;
        self.armed_double = None;
        self.transfer.drag_out_armed = None;
        if let Some(field) = &mut self.focus.text_field {
            field.selecting = false;
        }
    }

    /// The pointer is gone from its surface: no release, no cached cursor, no position.
    pub(in crate::wayland) fn forget_pointer(&mut self) {
        self.cursor_shown = None;
        self.pointer_at = None;
        self.finger_scroll = None;
        if !self.finger_presses() {
            self.transfer.drag_out_armed = None;
            self.armed = None;
            self.armed_double = None;
            self.last_click = None;
            // Its release never comes, so the next pointer's motion would go on selecting.
            if let Some(field) = &mut self.focus.text_field {
                field.selecting = false;
            }
        }
    }

    /// Does the `Leave` arm's work when no `wl_pointer` leave comes: a teardown destroys its surface from
    /// this side (ADR-0088), and an unplugged pointer may send none.
    pub(in crate::wayland) fn pointer_left_destroyed_surface(&mut self, index: usize) {
        let surface_id = self.surfaces[index].surface_id.clone();
        if let Some(&(_, position)) = self.pointer_at.as_ref().filter(|(at, _)| *at == surface_id) {
            if !self.finger_presses() {
                self.deliver_drag_move();
                self.fire_on_drag(&surface_id, position, DragPhase::End, None);
            }
            self.forget_pointer();
        } else if self.surfaces[index].last_hover.is_empty() {
            return;
        }
        let tree = self.client.scene().surface(&surface_id);
        sync_hover(&mut self.surfaces[index], self.client.lua(), tree, &[], true);
        self.sync_pointer(index);
    }

    /// Call a node's `on_click` with its rect (ADR-0050 decision 3); swallow handler raises.
    /// ADR-0046 rescue is for failed evaluation, not a misbehaving callback.
    pub(in crate::wayland::input) fn fire_on_click(
        &mut self,
        instance_id: &str,
        rect: LogicalRect,
        button: &str,
        local: crate::geometry::LogicalPoint,
        on_click: &Function,
        keyboard: bool,
    ) {
        // A pointer click after Enter or Space is a first click.
        if keyboard {
            self.last_click = None;
        }
        // `signal:set()` marks its own dirty flag (ADR-0044 decision 5); this call need not.
        crate::lua::focus::begin_callback(self.client.lua(), instance_id, keyboard);
        let outcome = call_on_click(self.client.lua(), on_click, rect, button, local, self.modifiers_held());
        crate::lua::warn_raised(on_click, outcome, format_args!("{instance_id}: on_click"));
        crate::lua::focus::end_callback(self.client.lua());
    }
}

/// Write all `hover` signals from `previous` and `tree` at `path` (ADR-0062). Previous signals
/// missing from `tree` clear to `false` without altering their last rect; pointer updates enable
/// `on_hover` and layout refreshes do not.
fn sync_hover(
    surface: &mut TrackedSurface,
    lua: &Lua,
    tree: Option<&layout::ResolvedNode>,
    path: &[&layout::ResolvedNode],
    fires_on_hover: bool,
) {
    // Skip the tree walk when no config registered `hover(name)` and nothing is tracked.
    if !crate::lua::signal::any_hover_registered(lua) && surface.last_hover.is_empty() {
        return;
    }
    let previous = std::mem::take(&mut surface.last_hover);
    let writes = layout::hover::reconcile_hover_writes(&previous, tree, path);
    let mut next: Vec<(crate::lua::signal::Signal, Option<Function>)> = Vec::new();
    for write in writes {
        let signal = write.signal.clone();
        let on_hover = write.on_hover.clone();
        let hovered = write.hovered;
        layout::hover::apply_hover_write(lua, write, fires_on_hover, &surface.surface_id);
        if signal.hover_handle().is_some() && (hovered || signal.is_pointer_entered()) {
            next.push((signal, on_hover));
        }
    }
    surface.last_hover = next;
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn pt(x: f32, y: f32) -> crate::geometry::LogicalPoint {
        crate::geometry::LogicalPoint { x, y }
    }

    #[test]
    fn only_the_buttons_a_config_can_name_are_handled_at_all() {
        assert_eq!(pointer_button_name(BTN_LEFT), Some("left"));
        assert_eq!(pointer_button_name(BTN_RIGHT), Some("right"));
        assert_eq!(pointer_button_name(BTN_MIDDLE), Some("middle"));
        assert_eq!(pointer_button_name(BTN_SIDE), Some("back"));
        assert_eq!(pointer_button_name(BTN_BACK), Some("back"));
        assert_eq!(pointer_button_name(BTN_EXTRA), Some("forward"));
        assert_eq!(pointer_button_name(BTN_FORWARD), Some("forward"));
        // `BTN_TASK` and a code off the end of the mouse range answer `None`: a config could not
        // tell them apart.
        assert_eq!(pointer_button_name(0x117), None);
        assert_eq!(pointer_button_name(0), None);
    }

    fn hover_bool(app: &App, name: &str) -> bool {
        app.client.lua().load(format!("return hover({name:?}):get()")).eval().unwrap()
    }

    fn hover_rect_box(app: &App, name: &str) -> (f32, f32, f32, f32) {
        let rect: mlua::Table = app.client.lua().load(format!("return hover_rect({name:?}):get()")).eval().unwrap();
        (rect.get("x").unwrap(), rect.get("y").unwrap(), rect.get("width").unwrap(), rect.get("height").unwrap())
    }

    #[test]
    fn layout_refresh_clears_removed_and_replaced_hover_signals_without_firing_on_hover() {
        let (mut app, _dir) = App::test_app(
            r#"
            log = {}
            mode = state("mode", "a")
            return panel {
                id = "bar",
                layer = "top",
                output = "active",
                width = 200,
                height = 80,
                child = row {
                    children = computed({mode}, function(which)
                        if which == "none" then return {} end
                        return {
                            rect {
                                id = "box",
                                width = 60,
                                height = 40,
                                hover = hover(which),
                                on_hover = function(over) log[#log + 1] = which .. ":" .. tostring(over) end,
                            }
                        }
                    end)
                }
            }
            "#,
        );

        // Enter hovered node `a`.
        app.pointer_event(0, (10.0, 10.0), &PointerEventKind::Enter { serial: 1 }, false);
        assert!(hover_bool(&app, "a"));
        assert_eq!(hover_rect_box(&app, "a"), (0.0, 0.0, 60.0, 40.0));
        assert_eq!(app.lua_log(), ["a:true"]);

        // Layout removes node `a`: signal clears, last rect stays, no `on_hover` on layout change.
        app.run_lua(r#"mode:set("none")"#);
        app.refresh_hover_after_layout();
        assert!(!hover_bool(&app, "a"));
        assert_eq!(hover_rect_box(&app, "a"), (0.0, 0.0, 60.0, 40.0));
        assert_eq!(app.lua_log(), ["a:true"]);

        // Next motion delivers the pending leave crossing and resets `entered` for re-entry.
        app.pointer_event(0, (12.0, 10.0), &PointerEventKind::Motion { time: 2 }, false);
        assert_eq!(app.lua_log(), ["a:true", "a:false"]);
        assert!(app.surfaces[0].last_hover.is_empty());

        // Re-adding `a` under the pointer restores `true` silently, and next motion fires `a:true`.
        app.run_lua(r#"mode:set("a")"#);
        app.refresh_hover_after_layout();
        assert!(hover_bool(&app, "a"));
        assert_eq!(app.lua_log(), ["a:true", "a:false"]);
        app.pointer_event(0, (14.0, 10.0), &PointerEventKind::Motion { time: 3 }, false);
        assert_eq!(app.lua_log(), ["a:true", "a:false", "a:true"]);

        // Replacing `hover("a")` with `hover("b")` on the retained node clears `a` and sets `b`.
        app.run_lua(r#"mode:set("b")"#);
        app.refresh_hover_after_layout();
        assert!(!hover_bool(&app, "a"));
        assert!(hover_bool(&app, "b"));
        assert_eq!(hover_rect_box(&app, "a"), (0.0, 0.0, 60.0, 40.0));
        assert_eq!(hover_rect_box(&app, "b"), (0.0, 0.0, 60.0, 40.0));
        assert_eq!(app.lua_log(), ["a:true", "a:false", "a:true"]);

        app.pointer_event(0, (16.0, 10.0), &PointerEventKind::Motion { time: 4 }, false);
        assert_eq!(app.lua_log(), ["a:true", "a:false", "a:true", "a:false", "b:true"]);

        app.pointer_event(0, (16.0, 10.0), &PointerEventKind::Leave { serial: 5 }, false);
        assert!(!hover_bool(&app, "b"));
        assert_eq!(hover_rect_box(&app, "b"), (0.0, 0.0, 60.0, 40.0));
        assert_eq!(app.lua_log(), ["a:true", "a:false", "a:true", "a:false", "b:true", "b:false"]);
        assert!(app.surfaces[0].last_hover.is_empty());
    }

    /// Hover rewritten after layout is the layout feeding itself, not a new write.
    #[test]
    fn a_node_that_shrinks_away_from_the_pointer_lets_the_loop_sleep() {
        let (mut app, _dir) = App::test_app(
            r#"
            local h, g = hover("h"), geometry("g")
            return panel { id = "bar", layer = "top", output = "active", width = 200, height = 80, child = row { children = {
                rect { height = 40, hover = h, geometry = g, width = h:map(function(on) return on and 20 or 40 end) },
                rect { height = 40, width = g:map(function(r) return r and r.width or 1 end) },
            } } }
            "#,
        );
        let turn = |app: &mut App| {
            if app.client.re_resolve_if_dirty() {
                app.refresh_hover_after_layout();
            }
        };
        for _ in 0..4 {
            turn(&mut app);
        }
        app.pointer_event(0, (30.0, 10.0), &PointerEventKind::Enter { serial: 1 }, false);
        assert!(hover_bool(&app, "h"));
        turn(&mut app);
        let row = &app.client.scene().surface("bar").unwrap().children[0];
        assert_eq!(row.children[1].rect.width, 20.0, "the reader of the new width gets its pass");
        let mut turns = 0;
        while app.client.next_wake_deadline().is_some() {
            turn(&mut app);
            turns += 1;
            assert!(turns < 10, "the loop never sleeps");
        }
        let row = &app.client.scene().surface("bar").unwrap().children[0];
        assert_eq!(row.children[0].rect.width, 40.0, "the node the pointer no longer covers dropped its hover");
    }

    /// The tween's end already owes its geometry reader a pass, which then moves a box from under a still pointer.
    #[test]
    fn a_box_moved_by_a_tweens_end_loses_its_hover() {
        let (mut app, _dir) = App::test_app(
            r#"
            local h, g = hover("h"), geometry("g")
            w = state("w", 20)
            return panel { id = "bar", layer = "top", output = "active", width = 200, height = 80, child = column { children = {
                rect { height = 40, width = w, geometry = g, animate = { width = { duration = 100 } } },
                row { children = {
                    rect { height = 40, width = g:map(function(r) return r and r.width or 1 end) },
                    rect { height = 40, width = 40, hover = h },
                    rect { height = 40, width = h:map(function(on) return on and 10 or 30 end) },
                } },
            } } }
            "#,
        );
        while app.client.re_resolve_if_dirty() {}
        app.pointer_event(0, (30.0, 60.0), &PointerEventKind::Enter { serial: 1 }, false);
        app.run_lua("w:set(60)");
        app.refresh_hover_after_layout();
        let started = app.client.scene().surface("bar").unwrap().children[0].children[0].tweens[0].started;
        app.client.tick_animations(&["bar".into()], started + std::time::Duration::from_millis(200));
        app.refresh_hover_after_layout();
        assert!(hover_bool(&app, "h"), "its reader has not moved it yet");
        let mut turns = 0;
        while app.client.next_wake_deadline().is_some() {
            app.client.re_resolve_if_dirty();
            app.refresh_hover_after_layout();
            turns += 1;
            assert!(turns < 10, "the loop never sleeps");
        }
        let row = &app.client.scene().surface("bar").unwrap().children[0].children[1];
        assert_eq!((row.children[1].rect.x, hover_bool(&app, "h")), (60.0, false));
        assert_eq!(row.children[2].rect.width, 30.0, "what reads the hover still draws it");
    }

    /// A wheel rewrites hover before the turn's pass, so it takes nothing from what that pass may owe.
    #[test]
    fn a_row_scrolled_under_the_pointer_that_shrinks_away_loses_its_hover() {
        use smithay_client_toolkit::seat::pointer::AxisScroll;
        let (mut app, _dir) = App::test_app(
            r#"
            local h = hover("h")
            return panel { id = "bar", layer = "top", output = "active", width = 200, height = 40,
                child = column { width = 200, height = 40, scroll = scroll("s"), children = {
                    rect { height = 40, width = 40 },
                    rect { height = 40, width = h:map(function(on) return on and 20 or 40 end), hover = h },
                } } }
            "#,
        );
        while app.client.re_resolve_if_dirty() {}
        app.pointer_event(0, (30.0, 10.0), &PointerEventKind::Enter { serial: 1 }, false);
        let scroll = AxisScroll { absolute: 40.0, ..AxisScroll::default() };
        let wheel =
            PointerEventKind::Axis { time: 1, horizontal: AxisScroll::default(), vertical: scroll, source: None };
        app.pointer_event(0, (30.0, 10.0), &wheel, false);
        assert!(hover_bool(&app, "h"));
        let mut turns = 0;
        while turns == 0 || app.client.next_wake_deadline().is_some() {
            app.client.re_resolve_if_dirty();
            app.refresh_hover_after_layout();
            turns += 1;
            assert!(turns < 10, "the loop never sleeps");
        }
        let list = &app.client.scene().surface("bar").unwrap().children[0];
        assert_eq!(list.children[1].rect.width, 40.0, "the row the pointer no longer covers dropped its hover");
    }

    #[test]
    fn a_pass_that_changes_no_hover_owes_no_other() {
        let (mut app, _dir) = App::test_app(
            r#"w = state("w", 10)
            return panel { id = "bar", layer = "top", output = "active", width = 200, height = 80,
                child = rect { width = 100, height = w, hover = hover("h") } }"#,
        );
        app.pointer_event(0, (5.0, 5.0), &PointerEventKind::Enter { serial: 1 }, false);
        app.client.re_resolve_if_dirty();
        app.run_lua("w:set(20)");
        app.refresh_hover_after_layout();
        assert!(app.client.next_wake_deadline().is_none());
    }

    /// Several drag events in one turn: each handler call measures from what the last one moved.
    #[test]
    fn a_drag_that_adds_up_its_moves_counts_each_once() {
        let (mut app, _dir) = App::test_app(
            r##"x, calls = state("x", 0), {}
            return panel { id = "p", layer = "top", output = "active", width = 400, height = 40, child = rect {
                width = 40, height = 40, translate = x:map(function(v) return { x = v, y = 0 } end),
                on_wheel = function() calls[#calls + 1] = "wheel" end,
                on_drag = function(_, p, phase, _, velocity)
                    calls[#calls + 1] = phase
                    speed = velocity.x
                    if phase == "start" then grab = p.x else x:set(x:get() + p.x - grab) end
                end } }"##,
        );
        let send = |app: &mut App, x: f64, kind: PointerEventKind| app.pointer_event(0, (x, 10.0), &kind, false);
        let motion = |time| PointerEventKind::Motion { time };
        let turn = |app: &mut App| {
            app.end_drag_batch();
            app.client.re_resolve_if_dirty();
            let calls: Vec<String> = app.client.lua().load("local c = calls calls = {} return c").eval().unwrap();
            (app.client.lua().load("return x:get()").eval::<f32>().unwrap(), calls.join(" "))
        };
        send(&mut app, 10.0, PointerEventKind::Enter { serial: 1 });
        send(&mut app, 10.0, PointerEventKind::Press { time: 0, button: BTN_LEFT, serial: 1 });
        assert_eq!(turn(&mut app), (0.0, "start".into()));
        for (time, x) in [(10, 15.0), (20, 20.0), (30, 25.0)] {
            send(&mut app, x, motion(time));
        }
        assert_eq!(turn(&mut app), (15.0, "move".into()), "only the newest of a run");
        assert_eq!(app.client.lua().load("return speed").eval::<f32>().unwrap(), 500.0, "over every motion");
        send(&mut app, 30.0, motion(40));
        use smithay_client_toolkit::seat::pointer::AxisScroll;
        let scroll = AxisScroll { value120: 120, ..AxisScroll::default() };
        let wheel =
            PointerEventKind::Axis { time: 41, horizontal: AxisScroll::default(), vertical: scroll, source: None };
        send(&mut app, 30.0, wheel);
        send(&mut app, 35.0, motion(42));
        assert_eq!(turn(&mut app), (25.0, "move wheel move".into()), "none moves across a wheel");
        send(&mut app, 40.0, motion(50));
        send(&mut app, 42.0, PointerEventKind::Release { time: 51, button: BTN_LEFT, serial: 2 });
        assert_eq!(turn(&mut app), (32.0, "move end".into()), "the release has its own position");
        send(&mut app, 42.0, PointerEventKind::Press { time: 60, button: BTN_LEFT, serial: 3 });
        send(&mut app, 47.0, motion(70));
        send(&mut app, 47.0, PointerEventKind::Leave { serial: 4 });
        assert_eq!(turn(&mut app), (37.0, "start move end".into()), "a leave ends where the motion was");
        send(&mut app, 50.0, PointerEventKind::Enter { serial: 5 });
        send(&mut app, 50.0, PointerEventKind::Press { time: 80, button: BTN_LEFT, serial: 6 });
        send(&mut app, 55.0, motion(90));
        app.pointer_left_destroyed_surface(0);
        assert_eq!(turn(&mut app), (42.0, "start move end".into()), "a closed surface sends no leave");
    }

    #[test]
    fn missing_tree_and_surface_teardown_clear_prior_hover_state() {
        let (mut app, _dir) = App::test_app(
            r#"
            log = {}
            return panel {
                id = "bar",
                layer = "top",
                output = "active",
                width = 200,
                height = 80,
                child = row {
                    hover = hover("dup"),
                    on_hover = function(over) log[#log + 1] = "first:" .. tostring(over) end,
                    children = {
                        rect {
                            width = 60,
                            height = 40,
                            hover = hover("dup"),
                            on_hover = function(over) log[#log + 1] = "second:" .. tostring(over) end,
                        },
                        rect {
                            width = 60,
                            height = 40,
                            hover = hover("x"),
                            on_hover = function(over) log[#log + 1] = "x:" .. tostring(over) end,
                        },
                    }
                }
            }
            "#,
        );

        // Enter second `rect`: `x` and the ancestor's `dup`, which its unhovered child does not undo.
        app.pointer_event(0, (70.0, 10.0), &PointerEventKind::Enter { serial: 1 }, false);
        app.pointer_event(0, (72.0, 10.0), &PointerEventKind::Motion { time: 2 }, false);
        assert!(hover_bool(&app, "dup"));
        assert!(hover_bool(&app, "x"));
        assert_eq!(app.surfaces[0].last_hover.len(), 2);
        assert_eq!(app.lua_log(), ["first:true", "x:true"], "once per crossing, not per motion");

        // Leaving from there calls the handler of the node left, not the last one declared.
        app.pointer_event(0, (72.0, 10.0), &PointerEventKind::Leave { serial: 3 }, false);
        assert!(!hover_bool(&app, "dup"));
        assert_eq!(app.lua_log()[2..], ["first:false", "x:false"]);
        app.pointer_event(0, (70.0, 10.0), &PointerEventKind::Enter { serial: 4 }, false);
        app.run_lua("log = {}");

        // Move onto first `rect`: `dup` stays on, so nothing is called, and the child speaks for it.
        app.pointer_event(0, (10.0, 10.0), &PointerEventKind::Motion { time: 5 }, false);
        assert!(hover_bool(&app, "dup"));
        assert!(!hover_bool(&app, "x"));
        assert_eq!(app.surfaces[0].last_hover.len(), 1);
        assert_eq!(app.lua_log(), ["x:false"]);
        assert_eq!(hover_rect_box(&app, "dup"), (0.0, 0.0, 120.0, 40.0), "the rect it turned on at");

        // Leaving from the child calls the child's handler; entering there takes its rect.
        app.pointer_event(0, (10.0, 10.0), &PointerEventKind::Leave { serial: 6 }, false);
        app.pointer_event(0, (10.0, 10.0), &PointerEventKind::Enter { serial: 7 }, false);
        assert_eq!(app.lua_log()[1..], ["second:false", "second:true"]);
        app.run_lua("log = {}");

        // No new tree during layout refresh clears `hover("dup")` silently while keeping rect.
        app.client.forget_surface("bar");
        app.refresh_hover_after_layout();
        assert!(!hover_bool(&app, "dup"));
        assert_eq!(hover_rect_box(&app, "dup"), (0.0, 0.0, 60.0, 40.0));

        // Surface teardown fires the pending leave with the callback of the node last hovered.
        app.drop_role_object(0);
        assert!(app.pointer_at.is_none());
        assert!(!hover_bool(&app, "dup"));
        assert_eq!(hover_rect_box(&app, "dup"), (0.0, 0.0, 60.0, 40.0));
        assert!(app.surfaces[0].last_hover.is_empty());
        assert_eq!(app.lua_log(), ["second:false"]);

        // One handler hears the whole region, whichever of the two nodes declares it.
        for on_first in [true, false] {
            let (mut app, _dir) = App::test_app(&format!(
                r#"log = {{}}
                local function box(heard)
                    return rect {{ width = 60, height = 40, hover = hover("pair"),
                        on_hover = heard and function(over) log[#log + 1] = tostring(over) end or nil }}
                end
                return panel {{ id = "bar", layer = "top", output = "active", width = 200, height = 80,
                    child = row {{ children = {{ box({on_first}), box(not {on_first}) }} }} }}"#
            ));
            app.pointer_event(0, (10.0, 10.0), &PointerEventKind::Enter { serial: 1 }, false);
            app.pointer_event(0, (70.0, 10.0), &PointerEventKind::Motion { time: 2 }, false);
            app.pointer_event(0, (70.0, 10.0), &PointerEventKind::Leave { serial: 3 }, false);
            assert_eq!(app.lua_log(), ["true", "false"], "handler on the first: {on_first}");
        }
    }

    /// #189. A transparent container over a click-outside catcher passes misses through to the
    /// sibling beneath it, while a painted card (including `#00000000` or a border) still blocks.
    #[test]
    fn a_transparent_container_passes_clicks_outside_its_children_to_lower_siblings() {
        let click = |app: &mut App, x: f64, y: f64| {
            app.inject_input(&shared::Inject {
                surface: "stage".into(),
                steps: vec![
                    shared::InputStep::Move { x, y },
                    shared::InputStep::Press(shared::InputButton::Left),
                    shared::InputStep::Release(shared::InputButton::Left),
                ],
            })
            .unwrap();
        };
        let counts = |app: &App| -> (i64, i64) {
            app.client.lua().load(r#"return state("outside", 0):get(), state("inside", 0):get()"#).eval().unwrap()
        };

        // Wrapped hit area (plain and with `hover` on the hit child), plus nested transparent wrapper.
        for extra_hit in ["", r#"hover = hover("dot"),"#] {
            let src = format!(
                r##"
                local outside, inside = state("outside", 0), state("inside", 0)
                local hit = rect {{ width = 80, height = 80, translate = {{ x = 100, y = 50 }}, {extra_hit}
                    on_click = function() inside:set(inside:get() + 1) end }}
                return panel {{
                    id = "stage", layer = "overlay", output = "active", width = 400, height = 200,
                    child = rect {{
                        width = "fill", height = "fill",
                        children = {{
                            rect {{ width = "fill", height = "fill",
                                on_click = function() outside:set(outside:get() + 1) end }},
                            rect {{ width = 400, height = 200, children = {{
                                rect {{ width = 400, height = 200, children = {{ hit }} }},
                            }} }},
                        }},
                    }},
                }}
                "##
            );
            let (mut app, _dir) = App::test_app(&src);
            click(&mut app, 140.0, 90.0);
            click(&mut app, 20.0, 30.0);
            assert_eq!(counts(&app), (1, 1), "extra_hit={extra_hit:?}");
        }

        // Solid cards (`background`, `#00000000`, `border_width > 0`, `effect.backdrop`) and explicit
        // `hittable = true` still block the catcher beneath; a bare `shader` without a handler
        // passes through like a transparent container.
        for (over, want_outside, want_inside) in [
            (r##"rect { width = 100, height = 100, background = "#1e1e2e" }"##, 0, 0),
            (r##"rect { width = 100, height = 100, background = "#00000000" }"##, 0, 0),
            (r##"rect { width = 100, height = 100, border_width = 2 }"##, 0, 0),
            (r##"rect { width = 100, height = 100, effect = { backdrop = { blur = 8 } } }"##, 0, 0),
            (r##"rect { width = 100, height = 100, effect = { backdrop = { brightness = 0.8 } } }"##, 0, 0),
            (
                r##"rect { width = 100, height = 100, hittable = false,
                    on_click = function() inside:set(inside:get() + 1) end,
                    children = { rect { width = 100, height = 100, hittable = true } } }"##,
                0,
                1,
            ),
            (r##"shader { width = 100, height = 100, source = "/tmp/fx.frag" }"##, 1, 0),
        ] {
            let src = format!(
                r##"
                local outside, inside = state("outside", 0), state("inside", 0)
                return panel {{
                    id = "stage", layer = "overlay", output = "active", width = 200, height = 200,
                    child = rect {{
                        width = "fill", height = "fill",
                        children = {{
                            rect {{ width = "fill", height = "fill",
                                on_click = function() outside:set(outside:get() + 1) end }},
                            {over},
                        }},
                    }},
                }}
                "##
            );
            let (mut app, _dir) = App::test_app(&src);
            click(&mut app, 50.0, 50.0);
            assert_eq!(counts(&app), (want_outside, want_inside), "{over}");
        }
    }

    /// #218: hiding the dragged node mid-drag keeps `pointer` in its own box, against the last box
    /// it had, rather than surface coordinates.
    #[test]
    fn a_dragged_node_hidden_mid_drag_reports_against_its_last_box() {
        let (mut app, _dir) = App::test_app(
            r#"
            log, hide = {}, state("hide", false)
            return panel { id = "rig", layer = "overlay", output = "active", width = 600, height = 300,
                child = rect { width = "fill", height = "fill", children = {
                    rect { width = 60, height = 60, translate = { x = 100, y = 100 },
                        visible = hide:map(function(h) return not h end),
                        on_drag = function(_, p, phase) log[#log + 1] = string.format("%s %g,%g", phase, p.x, p.y) end },
                } } }
            "#,
        );
        let step = |app: &mut App, steps| app.inject_input(&shared::Inject { surface: "rig".into(), steps }).unwrap();
        use shared::{InputButton::Left, InputStep::*};
        step(&mut app, vec![Move { x: 130.0, y: 130.0 }, Press(Left), Move { x: 200.0, y: 140.0 }]);
        app.run_lua("hide:set(true)");
        step(&mut app, vec![Move { x: 450.0, y: 160.0 }, Release(Left)]);
        assert_eq!(app.lua_log(), ["start 30,30", "move 100,40", "move 350,60", "end 350,60"]);
    }

    /// The cursor follows what a pass or a scroll puts under a resting pointer; `mantle input` never sets it.
    #[test]
    fn a_resting_pointers_cursor_follows_what_comes_under_it() {
        use cursor_icon::CursorIcon::{Pointer, Text, Wait};
        let mut wire = crate::wayland::test_support::Wire::new(
            r#"shape = state("shape", "text")
            return panel { id = "rig", layer = "overlay", output = "TEST", width = 200, height = 100,
                child = column { width = 200, height = 100, scroll = scroll("list"), children = {
                    rect { width = 200, height = 100, cursor = shape },
                    rect { width = 200, height = 300, cursor = "wait" } } } }"#,
        );
        wire.mock.send_seat_capabilities(&wire.app, 1);
        wire.roundtrip();
        let app = &mut wire.app;
        app.set_surface_size(0, (200, 100));
        app.client.re_resolve_if_dirty();
        let at = (50.0, 50.0);
        app.pointer_event(0, at, &PointerEventKind::Enter { serial: 1 }, false);
        assert_eq!(app.cursor_shown, Some(Text));
        app.run_lua(r#"shape:set("pointer")"#);
        app.refresh_hover_after_layout();
        assert_eq!(app.cursor_shown, Some(Pointer), "the node's bound cursor changed");
        let down = smithay_client_toolkit::seat::pointer::AxisScroll { value120: 360, ..Default::default() };
        app.scroll_at(0, at, &Default::default(), &down, None);
        assert_eq!(app.cursor_shown, Some(Wait), "another node scrolled under it");

        let steps = vec![shared::InputStep::Wheel { x: at.0, y: at.1, dy: -3.0 }];
        app.inject_input(&shared::Inject { surface: "rig".into(), steps }).unwrap();
        assert_ne!(app.cursor_shown, Some(Pointer), "an injected pointer leaves the real cursor alone");
        app.pointer_event(0, at, &PointerEventKind::Motion { time: 2 }, false);
        assert_eq!(app.cursor_shown, Some(Pointer));
    }

    /// A mouse unplugged mid-drag sends no release and, on some compositors, no leave.
    #[test]
    fn a_pointer_that_goes_away_ends_its_drag_and_hover() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"
            log = {}
            return panel { id = "rig", layer = "overlay", output = "TEST", width = 600, height = 300,
                child = row { children = { rect { width = 60, height = 60, hover = hover("box"),
                    on_hover = function(over) log[#log + 1] = "hover " .. tostring(over) end,
                    on_drag = function(_, _, phase) log[#log + 1] = phase end },
                    textfield { width = 100, height = 60, on_change = function() end } } } }
            "#,
        );
        mock.send_seat_capabilities(&app, 1);
        queue.roundtrip(&mut app).unwrap();
        assert!(app.pointer.is_some());
        let index = app.surfaces.iter().position(|surface| surface.surface_id == "rig@TEST").unwrap();
        app.set_surface_size(index, (600, 300));
        app.map_on_configure(index);
        use shared::{InputButton::Left, InputStep::*};
        let steps = vec![Move { x: 30.0, y: 30.0 }, Press(Left)];
        app.inject_input(&shared::Inject { surface: "rig".into(), steps }).unwrap();
        assert_eq!(app.lua_log(), ["hover true", "start"]);
        mock.send_seat_capabilities(&app, 0);
        queue.roundtrip(&mut app).unwrap();
        assert!(app.pointer.is_none());
        assert_eq!(app.lua_log(), ["hover true", "start", "end", "hover false"]);

        mock.send_seat_capabilities(&app, 1);
        queue.roundtrip(&mut app).unwrap();
        let steps = vec![Move { x: 100.0, y: 30.0 }, Press(Left)];
        app.inject_input(&shared::Inject { surface: "rig".into(), steps }).unwrap();
        let selecting = |app: &App| app.focus.text_field.as_ref().map(|field| field.selecting);
        assert_eq!(selecting(&app), Some(true));
        mock.send_seat_capabilities(&app, 0);
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(selecting(&app), Some(false), "a replacement mouse must not go on selecting");
    }
}
