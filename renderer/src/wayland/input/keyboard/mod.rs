//! Keyboard input: which `textfield` takes the keys, plain edits delivered to Lua (ADR-0092), and
//! `secure_submit` keystrokes, which become a `SecureSubmit` frame without a Lua value holding
//! plaintext (ADR-0005/0027).

use shared::debug;

use super::*;
use crate::lua::call_logged;

mod edit;
mod focus;
mod on_key;
mod plain;
mod rows;
mod secure;
pub(in crate::wayland::input) use edit::{EditHistory, Span, Unit, extend_by_unit, unit_range};
pub(in crate::wayland) use focus::{ControlKind, Focus, FocusedControl, secure_target_at};
pub(crate) use on_key::HeldPress;
pub(super) use on_key::take_press;
pub(in crate::wayland) use secure::SecureSlot;

/// Innermost pressed `textfield` (ADR-0092): masked fields address a capability and never Lua
/// (ADR-0005); plain fields send edits to Lua.
#[derive(Debug)]
pub(super) enum FieldTarget {
    Masked {
        id: layout::scene::NodeId,
        target: node::SecureSubmitTarget,
    },
    Plain {
        /// Node identity lets paint find it across passes that move it (ADR-0099).
        id: layout::scene::NodeId,
        callbacks: PlainCallbacks,
        escape: Escape,
    },
}

/// The callbacks a plain field declares.
#[derive(Debug, Clone, Default)]
pub(super) struct PlainCallbacks {
    pub(super) on_change: Option<Function>,
    pub(super) on_submit: Option<Function>,
    pub(super) on_cancel: Option<Function>,
}

/// The `textfield` a press focuses (ADR-0050 decision 4, ADR-0092): a `secure_submit` table makes it
/// masked, callbacks make it plain. `None` for a masked field without a destination or a plain one
/// without callbacks, which could not use the keyboard. `paint_style` parses the destination during
/// `Scene::apply`, so a malformed one fails the pass. Plain fields use the stable `NodeId` (ADR-0099);
/// [`ArmedClick`] still uses a rect because press/release trees rarely move.
pub(super) fn focused_field(path: &[&layout::ResolvedNode]) -> Option<FieldTarget> {
    field_target(path, false)
}

/// [`focused_field`], optionally reading a disabled field too: `set_text` never takes focus.
fn field_target(path: &[&layout::ResolvedNode], disabled_too: bool) -> Option<FieldTarget> {
    let field = path.iter().rev().find(|node| node.kind == "textfield")?;
    let node::PaintStyle::TextField { target, escape, .. } = field.paint.as_ref()? else {
        return None;
    };
    if field.is_disabled_field() && !disabled_too {
        return None;
    }
    if let Some(target) = target {
        return Some(FieldTarget::Masked { id: field.id, target: target.clone() });
    }
    // Refused by `resolve_declared` unless a function, so an error here cannot happen.
    use node::fields::textfield;
    let properties = &field.properties;
    let callbacks = PlainCallbacks {
        on_change: textfield::on_change.read(properties).ok().flatten(),
        on_submit: textfield::on_submit.read(properties).ok().flatten(),
        on_cancel: textfield::on_cancel.read(properties).ok().flatten(),
    };
    if callbacks.on_change.is_none() && callbacks.on_submit.is_none() {
        return None;
    }
    Some(FieldTarget::Plain { id: field.id, callbacks, escape: *escape })
}

/// Focused plain `textfield`, its Lua callbacks, and readable draft (ADR-0092).
/// The `String` outlives keyboard focus while the node exists (ADR-0108); `focus.keyboard`
/// controls current keys and caret drawing.
#[derive(Debug, Clone)]
pub(in crate::wayland) struct FocusedTextField {
    pub(in crate::wayland) surface_id: String,
    pub(in crate::wayland) id: layout::scene::NodeId,
    pub(in crate::wayland) buffer: String,
    /// `(anchor, caret)` byte offsets into `buffer`; equal means a bare caret. Held here beside
    /// the draft rather than in the resolved tree, for the reason the draft is (ADR-0236).
    pub(super) selection: (usize, usize),
    pub(in crate::wayland::input) history: EditHistory,
    /// Still typed into; off after a press elsewhere or focus on another control: text kept, no caret, no keys.
    pub(super) typing: bool,
    /// The pointer is down inside it, so motion extends the selection (ADR-0236).
    pub(super) selecting: bool,
    /// What a drag or Shift+press grows by, and the span it keeps selected.
    pub(super) span: Span,
    /// The left press that last selected here, which the next may continue as a double or triple click.
    pub(super) click: Option<super::pointer::Click>,
    /// The x a run of Up and Down in a `multiline` field keeps to, field-local, and the font
    /// generation it was taken under.
    pub(super) goal_x: Option<(f32, u64)>,
    /// A caret at a mid-word wrap belongs to the row it ends, not the next ([`crate::text::field_rows::row_of`]).
    pub(super) upstream: bool,
    pub(super) callbacks: PlainCallbacks,
    pub(super) escape: Escape,
}

/// Focused `secure_submit` field and declaring surface. The node id distinguishes fields with the
/// same destination; the surface id distinguishes live keyboard focus from a client-destroyed
/// surface, which need not receive `wl_keyboard.leave`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::wayland) struct FocusedField {
    /// `"{id}@{output}"` instance id declaring the field.
    pub(in crate::wayland) surface_id: String,
    pub(in crate::wayland) id: layout::scene::NodeId,
    pub(in crate::wayland) target: node::SecureSubmitTarget,
}

impl FocusedField {
    /// Whether `other` is this node with this action, whatever its `name` says now.
    fn is_at(&self, other: &Self) -> bool {
        (&self.surface_id, self.id, self.target.action) == (&other.surface_id, other.id, other.target.action)
    }
}

/// One key event's action for a focused `textfield`; borrow the SCTK `KeyEvent` text, avoiding
/// another allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyAction<'a> {
    Append(&'a str),
    /// How far one erase reaches, from the caret. A selection outranks it: what is highlighted is
    /// what goes, whichever key asked.
    Erase(Motion),
    /// Caret motion on a plain field; masked fields ignore it (ADR-0064).
    Move(Motion),
    /// Escape clears and stays in the field.
    Clear,
    Submit,
    /// Ctrl+A on a plain field; masked fields ignore it, having no selection to make.
    SelectAll,
    Undo,
    Redo,
    Ignore,
}

/// Where an arrow or Home/End puts the caret.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Start,
    End,
    /// A `multiline` field's visual rows, resolved against its layout into [`Motion::To`].
    Up,
    Down,
    RowStart,
    RowEnd,
    To(usize),
}

/// Whether `event` is the chord key for the lowercase `letter`: by what it types, or by where it
/// sits, evdev `raw_code`, when it types a non-Latin letter (ADR-0238 decision 2). Under an Arabic
/// or Cyrillic layout the keysym is that layout's own letter, and asking only what it types loses
/// the chord to exactly the people most likely to be using one. Punctuation, digits, dead keys and
/// accented Latin letters take none. ponytail: Latin is U+0000-024F and U+1E00-1EFF, so IPA and
/// Latin Extended-C/D/E count as other scripts. Upgrade: a script lookup if a layout types those.
fn chord_letter(event: &KeyEvent, letter: char, raw_code: u32) -> bool {
    match event.keysym.key_char() {
        Some(typed) if typed.is_ascii_alphabetic() => typed.eq_ignore_ascii_case(&letter),
        Some('\0'..='\u{24F}' | '\u{1E00}'..='\u{1EFF}') | None => false,
        Some(typed) => typed.is_alphabetic() && event.raw_code == raw_code,
    }
}

/// The clipboard action Ctrl plus X, C or V asks for; a masked field has no selection to cut or
/// copy, so only paste reaches it. The codes are evdev's (linux/input-event-codes.h).
fn clipboard_chord(event: &KeyEvent, masked: bool) -> Option<crate::lua::focus::FieldAction> {
    use crate::lua::focus::FieldAction;
    if chord_letter(event, 'v', 47) {
        Some(FieldAction::Paste)
    } else if masked {
        None
    } else if chord_letter(event, 'x', 45) {
        Some(FieldAction::Cut)
    } else {
        chord_letter(event, 'c', 46).then_some(FieldAction::Copy)
    }
}

/// Convert one `wl_keyboard` key for a focused `textfield`. A masked one uses xkb, not `zwp_text_input_v3`:
/// without an IME, text-input-v3 emits no `commit_string`; a dormant binding could also let the compositor
/// route an IME into the buffer and create two writers (ADR-0027 amendment). No IDL is added: secure
/// bytes go to the native buffer and Supervisor (ADR-0005); misses are [`KeyAction::Ignore`].
///
/// Filter control characters by text, not keysym: xkbcommon returns C0 text for Escape, Tab, and
/// Return, and appending it would put an invisible ESC in a PAM password. Ignore repeated Enter;
/// `submit_frame_for` zeroizes on submit, so repeat would send an empty PAM attempt.
fn key_action<'a>(event: &'a KeyEvent, repeat: bool, ctrl: bool, shift: bool) -> KeyAction<'a> {
    let (selects_all, z, y) =
        (chord_letter(event, 'a', 30), chord_letter(event, 'z', 44), chord_letter(event, 'y', 21));
    // Ctrl reaches editing, word motion and select-all. Every other chord belongs to the
    // compositor, and swallowing it here would take it from them.
    if ctrl {
        return match event.keysym {
            Keysym::BackSpace => KeyAction::Erase(Motion::WordLeft),
            Keysym::Delete | Keysym::KP_Delete => KeyAction::Erase(Motion::WordRight),
            Keysym::Left | Keysym::KP_Left => KeyAction::Move(Motion::WordLeft),
            Keysym::Right | Keysym::KP_Right => KeyAction::Move(Motion::WordRight),
            _ if selects_all => KeyAction::SelectAll,
            _ if z && !repeat => {
                if shift {
                    KeyAction::Redo
                } else {
                    KeyAction::Undo
                }
            }
            _ if y && !repeat => KeyAction::Redo,
            _ => KeyAction::Ignore,
        };
    }
    match event.keysym {
        Keysym::Return | Keysym::KP_Enter | Keysym::Escape if repeat => KeyAction::Ignore,
        Keysym::Return | Keysym::KP_Enter => KeyAction::Submit,
        Keysym::BackSpace => KeyAction::Erase(Motion::Left),
        Keysym::Delete | Keysym::KP_Delete => KeyAction::Erase(Motion::Right),
        // PAM counts wrong attempts; Escape clears a mistyped password without Backspace-per-char.
        Keysym::Escape => KeyAction::Clear,
        Keysym::Left | Keysym::KP_Left => KeyAction::Move(Motion::Left),
        Keysym::Right | Keysym::KP_Right => KeyAction::Move(Motion::Right),
        Keysym::Home | Keysym::KP_Home => KeyAction::Move(Motion::Start),
        Keysym::End | Keysym::KP_End => KeyAction::Move(Motion::End),
        _ => match event.utf8.as_deref() {
            Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => KeyAction::Append(text),
            _ => KeyAction::Ignore,
        },
    }
}

/// Keyboard focus selected by the compositor; `keyboard_interactivity` controls eligibility, and
/// `wl_keyboard` enter/leave reports the result. Dispatch is delegated by `delegate_dispatch2!`.
impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        // Ignore already-held `raw`/`keysyms`. An enter may name a surface destroyed after the
        // compositor sent it (`visible` flip or output change); `None` is not an error.
        self.focus.keyboard = self.surface_id_for(surface).map(str::to_string);
        let armed_unasked = self.focus.awaiting_keyboard.take().is_some();
        self.prune_control_focus();
        self.sync_focused();
        // Redraw the caret of a field whose keyboard returned (ADR-0108; see `leave`).
        self.mark_focused_text_field_changed();
        // Include shown child popups, where a panel password prompt lives
        // (see [`App::keyboard_focus_scope`]).
        let scope = self.keyboard_focus_scope();
        // A scope with exactly one `secure_submit` becomes typable without a click.
        // Not over a plain field whose press brought the keyboard: `leave` cleared both marks of an older one.
        let pressed = self.focus.text_field.as_ref().is_some_and(|field| field.click.is_some())
            || !armed_unasked && self.focus.control.as_ref().is_some_and(|c| c.kind == focus::ControlKind::Plain);
        let shown = self.shown_secure_fields(&scope);
        self.follow_held_secure(&scope, &shown);
        let before = std::mem::replace(&mut self.focus.shown_secure, shown);
        let chosen = pressed && !self.focus.secure_claims_keys() && self.restore_typing_control_on_enter(&scope);
        let next =
            if chosen { None } else { self.field_the_scope_declares(&scope, self.focus.secure.as_deref(), &before) };
        match (&self.focus.keyboard, &next) {
            (None, _) => debug!(2; "keyboard focus entered an untracked surface; not tracking it"),
            (Some(id), Some(field)) => debug!(
                2; "keyboard focus entered {id} and takes {}'s `secure_submit` field ({})",
                field.surface_id, field.target.action
            ),
            // Report the searched popup scope so "no field" distinguishes out-of-reach from hidden.
            (Some(id), None) => debug!(
                2; "keyboard focus entered {id}, and neither it nor its shown popups {:?} declare a sole `secure_submit` field",
                &scope[1..]
            ),
        }
        // Always disarm when nothing is found, or keys remain addressed to the previous field.
        self.focus_secure_submit(next);
        let secure_armed = self.focus.secure_claims_keys();
        if armed_unasked {
            self.move_control_to_secure();
        }
        // ADR-0112: absent masked focus or an already-typing plain field, scope `autofocus` takes
        // keys; focus-follows-mouse may enter repeatedly, so a typing field keeps its draft.
        let typing_restored = !secure_armed && self.restore_typing_control_on_enter(&scope);
        // A field a press stopped would keep `autofocus` from arming once the held field hides.
        if self.focus.held_secure.is_some() && self.focus.text_field.as_ref().is_some_and(|field| !field.typing) {
            self.focus_text_field(None);
        }
        (self.focus.armed_control, self.focus.cancelled_field, self.focus.left_autofocus) = (None, None, None);
        if focus::should_arm_autofocus(secure_armed, typing_restored, self.focus.control.as_ref()) {
            self.arm_autofocus(&scope);
        }
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        let scope = self.keyboard_focus_scope();
        // Clear unconditionally: protocol orders old-surface leave before new-surface enter.
        let left = self.focus.keyboard.take().unwrap_or_else(|| "an untracked surface".to_string());
        self.invalidate_text_input_focus();
        self.set_control_focus(None);
        // ADR-0050 decision 4: elsewhere means no submit will arrive; clear secure focus. An armed click
        // stays: niri takes the keyboard from an on-demand panel between a press elsewhere and its release.
        self.focus_secure_submit(None);
        if let Some(field) = self.focus.text_field.as_mut() {
            field.history.clear();
        }
        self.forget_press_in(&scope);
        // Keep the plain draft (ADR-0108): OnDemand/focus-follows-mouse temporarily removes the
        // keyboard, not the reply. It stops keys/caret until focus returns.
        self.mark_focused_text_field_changed();
        self.keyboard_lost();
        debug!(2; "keyboard focus left {left}");
    }

    // Keys reach Lua through `on_key` and `on_escape`; `secure_submit` (ADR-0005) sends `KeyEvent`
    // bytes through native `SecureBuffer` to Supervisor, never Lua. See [`key_action`].
    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        mut event: KeyEvent,
    ) {
        self.deliver_drag_move();
        // xkb still gives a chord its character. Dropped here, not read from the modifiers later, so a
        // held chord's repeats stay silent once the modifier is let go, and typing goes on under a new one.
        if self.held.chords() {
            event.utf8 = None;
        }
        on_key::take_press(&mut self.pressed_keys, event.raw_code);
        if self.held.ctrl {
            self.prune_secure_focus();
            self.prune_text_field_focus();
            // Only a field that takes the chord keeps it; with none focused it bubbles to `on_key`.
            let field_takes = self.secure_field_takes_keys()
                || self.focus.text_field.as_ref().is_some_and(|field| self.text_field_takes_keys(field));
            if field_takes && let Some(action) = clipboard_chord(&event, self.secure_field_takes_keys()) {
                self.repeating = None;
                self.run_field_action(action, Some(serial));
                return;
            }
        }
        self.key_serial = Some(serial);
        self.apply_key(&event, false, Some(serial));
        self.arm_repeat(event);
    }

    /// The compositor's rate and delay. SCTK offers this for a repeat outside calloop, which is
    /// what [`App::fire_due_repeat`] is: taking the seat's own numbers rather than picking any.
    fn update_repeat_info(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        self.repeat_info = match info {
            RepeatInfo::Repeat { rate, delay } => Some((
                std::time::Duration::from_millis(u64::from(delay)),
                std::time::Duration::from_secs(1) / rate.get(),
            )),
            RepeatInfo::Disable => None,
        };
        self.repeating = None;
    }

    /// A repeat the compositor sends (`wl_seat` v10). SCTK gives it no `utf8`, so the press it repeats is
    /// replayed. One whose press is gone is dropped: what held it lost focus, and the key may belong to a
    /// password.
    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.deliver_drag_move();
        let held = self.repeating.as_ref().filter(|(held, _)| held.raw_code == event.raw_code);
        let Some(press) = held.map(|(held, _)| held.clone()) else { return };
        self.apply_key(&press, true, None);
    }

    // SCTK release events have no `utf8` and edit no buffer. A release stops the repeat it started,
    // unless a newer press has taken it over, and reaches `on_key_release` if its press was heard.
    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.deliver_drag_move();
        if self.repeating.as_ref().is_some_and(|(held, _)| held.raw_code == event.raw_code) {
            self.repeating = None;
        }
        self.release_offered_key(event.raw_code);
    }

    /// Shift turns a caret motion into a selection and Ctrl reaches editing bindings (ADR-0236); all
    /// four reach `on_key`.
    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
        self.held = Held { ctrl: modifiers.ctrl, shift: modifiers.shift, alt: modifiers.alt, logo: modifiers.logo };
    }
}

impl App {
    /// For `leave`, a destroyed focused surface and a removed keyboard. A Shift released while
    /// someone else holds the keyboard sends no `modifiers` here, and a stale one turns the next
    /// press into a selection the user never made (ADR-0236). The release that would stop a repeat
    /// or reach `on_key_release` does not arrive either. A paste's target lost focus with it.
    pub(in crate::wayland) fn keyboard_lost(&mut self) {
        self.transfer.paste = None;
        self.held = Held::default();
        self.repeating = None;
        self.pressed_keys.clear();
    }

    /// Whether `instance_id` is still a surface this process has a live `wl_surface` for.
    /// `TrackedRole::wl_surface` is the right test: it answers `None` for both shapes a gone
    /// surface takes, the entry removed outright ([`App::destroy_surface_by_id`]) or kept with its
    /// role object dropped ([`App::drop_role_object`]).
    fn surface_is_live(&self, instance_id: &str) -> bool {
        self.surfaces.iter().any(|tracked| tracked.surface_id == instance_id && tracked.role.wl_surface().is_some())
    }

    /// Once the keyboard is gone from `scope`: a press there did not bring the next `enter`. One on another
    /// surface may have taken the keyboard to it, so its mark stays for that `enter`.
    pub(in crate::wayland) fn forget_press_in(&mut self, scope: &[String]) {
        if let Some(field) = self.focus.text_field.as_mut() {
            field.click.take_if(|_| scope.contains(&field.surface_id));
        }
    }

    /// The surfaces a keystroke arriving now can reach: whichever surface holds keyboard focus,
    /// followed by every popup currently shown under it. Empty when nothing here holds the
    /// keyboard, or when the compositor's focus names a surface this process no longer tracks.
    ///
    /// The popups are the point. `wl_keyboard` focus is one surface, but an `xdg_popup` is only
    /// handed it by niri when its parent already held the keyboard at the moment the popup mapped.
    /// A config that raises a surface's `keyboard_interactivity` from a click inside a popup already
    /// shown under it gets the keys on that surface while the field that wants them is on the popup.
    pub(in crate::wayland) fn keyboard_focus_scope(&self) -> Vec<String> {
        self.focus.keyboard.as_deref().map(|focused| self.scope_of(focused)).unwrap_or_default()
    }

    /// `focused` and every popup shown under it: the scope a keystroke would reach if it held the keyboard.
    pub(in crate::wayland) fn scope_of(&self, focused: &str) -> Vec<String> {
        let Some(index) = self.surfaces.iter().position(|tracked| tracked.surface_id == focused) else {
            return Vec::new();
        };
        let mut popups = Vec::new();
        self.shown_popups_under(index, &mut popups);
        let mut scope = vec![focused.to_string()];
        scope.extend(popups.into_iter().map(|popup| self.surfaces[popup].surface_id.clone()));
        scope
    }

    fn scoped_trees<'a>(&'a self, scope: &'a [String]) -> Vec<(&'a str, &'a layout::ResolvedNode)> {
        scope.iter().filter_map(|id| self.client.scene().surface(id).map(|tree| (id.as_str(), tree))).collect()
    }

    /// Focus for `surface_id` in `layout::paint::FieldFocus` form. Keep masked `{ capability,
    /// action }` routing here; paint receives only its filled count, and the text only while the
    /// field is `masked = false`.
    pub(in crate::wayland) fn field_focus_for(&self, surface_id: &str) -> Option<layout::paint::FieldFocus<'_>> {
        if let Some(focused) = self.focus.secure.as_ref().filter(|f| f.surface_id == surface_id) {
            return Some(layout::paint::FieldFocus::Masked {
                id: focused.id,
                target: &focused.target,
                filled: focused.buffer.grapheme_count(),
                slots: &focused.slots.0,
                revealed: focused.revealed.then(|| std::str::from_utf8(focused.buffer.expose_secret()).ok()).flatten(),
            });
        }
        let focused = self.focus.text_field.as_ref().filter(|f| f.surface_id == surface_id)?;
        if self.text_field_takes_keys(focused)
            && let Some(preedit) = self.text_input.composing(surface_id, focused.id)
        {
            return Some(layout::paint::FieldFocus::Composing {
                id: focused.id,
                text: &focused.buffer,
                selection: focused.selection,
                preedit: &preedit.text,
                cursor: preedit.cursor,
                caret_on: self.caret_on(std::time::Instant::now()),
            });
        }
        let (anchor, caret) = focused.selection;
        Some(layout::paint::FieldFocus::Plain {
            id: focused.id,
            text: &focused.buffer,
            caret: self.text_field_takes_keys(focused).then_some((anchor, caret, focused.upstream)),
            caret_on: self.caret_on(std::time::Instant::now()),
        })
    }

    /// Holds `event` for repeat when repeating it would do anything: an Enter would only wake the loop to
    /// reach [`KeyAction::Ignore`]. A newer press takes the timer over, except a modifier's: the key held
    /// under it goes on repeating, in the compositor too.
    fn arm_repeat(&mut self, event: KeyEvent) {
        if event.keysym.is_modifier_key() {
            return;
        }
        let repeats = self.is_plain_tab(&event)
            || !matches!(self.field_key_action(&event, true), KeyAction::Ignore)
            || self.key_route(&event).is_some_and(|route| !self.route_handlers(&route, false).is_empty());
        let due = self.repeat_info.map(|(delay, _)| std::time::Instant::now() + delay);
        self.repeating = repeats.then_some((event, due));
    }

    /// When the held key next repeats, for `poll`'s timeout.
    pub(in crate::wayland) fn next_repeat_deadline(&self) -> Option<std::time::Instant> {
        self.repeating.as_ref().and_then(|(_, due)| *due)
    }

    /// Delivers the held key if its moment has come. One per turn, counted from now rather than
    /// from the moment missed: a loop that slept through several owes one keystroke, not a burst.
    pub(in crate::wayland) fn fire_due_repeat(&mut self) {
        let now = std::time::Instant::now();
        let Some((_, interval)) = self.repeat_info else { return };
        let Some((event, _)) = self.repeating.as_ref().filter(|(_, due)| due.is_some_and(|due| due <= now)) else {
            return;
        };
        let event = event.clone();
        self.apply_key(&event, true, None);
        if let Some((_, due)) = self.repeating.as_mut() {
            *due = Some(now + interval);
        }
    }

    /// Apply one key to either field kind (ADR-0092), pruning both focuses once before dispatch. A key
    /// no plain field takes bubbles through `on_key`; an armed secure field never lets Lua hear one.
    pub(super) fn apply_key(&mut self, event: &KeyEvent, repeat: bool, serial: Option<u32>) {
        let had_secure = self.focus.secure.is_some();
        self.prune_secure_focus();
        // A repeat pressed while a secure field was armed must not land in whatever sits behind it
        // when pruning drops the field mid-hold (`focus_secure_submit` also stops further repeats).
        if repeat && had_secure && self.focus.secure.is_none() {
            return;
        }
        self.prune_text_field_focus();
        self.prune_control_focus();
        // A Tab chord whose press went to `on_key` does not move focus once its modifier is let go.
        let offered = repeat && on_key::was_offered(&self.pressed_keys, event.raw_code);
        if !offered && self.apply_tab_key(event) {
            return;
        }
        let handler = (event.keysym == Keysym::Escape).then(|| self.surface_escape_handler(repeat)).flatten();
        if self.focus.secure.is_none() {
            let taken = self.apply_plain_key(event, repeat);
            if !taken && self.deliver_on_key(event, repeat) {
                return;
            }
        }
        if self.apply_activation(event, repeat, serial) {
            return;
        }
        self.apply_secure_key(event, repeat);
        if let Some((id, on_escape)) = handler {
            call_logged(&on_escape, (), format_args!("{id}: on_escape"));
        }
    }

    /// The release of `raw_code`, to the `on_key_release` of where its press was offered to `on_key`.
    pub(super) fn release_offered_key(&mut self, raw_code: u32) {
        let Some(press) = on_key::take_press(&mut self.pressed_keys, raw_code) else { return };
        self.deliver_on_key_release(&press);
    }

    /// The `on_escape` this Escape press fires, resolved before the fields clear or drop focus.
    fn surface_escape_handler(&self, repeat: bool) -> Option<(String, Function)> {
        let plain = self.focus.text_field.as_ref().filter(|field| self.text_field_takes_keys(field)).map(|field| {
            let composing = self.text_input.composing(&field.surface_id, field.id).is_some();
            (field.escape, !field.buffer.is_empty(), composing, field.callbacks.on_cancel.is_some())
        });
        let secure = self.focus.secure.as_ref().map(|field| {
            let cancels = self
                .client
                .scene()
                .surface(&field.surface_id)
                .is_some_and(|tree| secure::secure_on_cancel(tree, field).is_some());
            (!field.buffer.is_empty(), cancels)
        });
        if !focus::surface_gets_escape(repeat, self.held.ctrl, plain, secure) {
            return None;
        }
        let scope = self.keyboard_focus_scope();
        focus::escape_handler(&self.scoped_trees(&scope)).map(|(id, f)| (id.to_string(), f))
    }
}

#[cfg(test)]
pub(in crate::wayland) mod tests {
    use super::super::tests::hit_node;
    use super::*;

    #[test]
    fn ctrl_x_c_v_map_to_cut_copy_paste_and_a_masked_field_only_pastes() {
        use crate::lua::focus::FieldAction::{Copy, Cut, Paste};
        let at = |keysym, utf8, raw_code| KeyEvent { raw_code, ..key(keysym, Some(utf8)) };
        let qwerty = [at(Keysym::x, "x", 45), at(Keysym::c, "c", 46), at(Keysym::v, "v", 47)];
        assert_eq!(qwerty.each_ref().map(|event| clipboard_chord(event, false)), [Some(Cut), Some(Copy), Some(Paste)]);
        assert_eq!(qwerty.each_ref().map(|event| clipboard_chord(event, true)), [None, None, Some(Paste)]);

        // ADR-0238 decision 2: a Latin keysym decides, so Dvorak's X (QWERTY B) cuts and its Q
        // (QWERTY X) does not.
        let dvorak = [at(Keysym::x, "x", 48), at(Keysym::c, "c", 23), at(Keysym::v, "v", 52)];
        assert_eq!(dvorak.each_ref().map(|event| clipboard_chord(event, false)), [Some(Cut), Some(Copy), Some(Paste)]);
        assert_eq!(clipboard_chord(&at(Keysym::q, "q", 45), false), None);
    }
    use crate::layout::secure_submit::sole_secure_submit;
    use crate::layout::secure_submit::tree_can_authenticate;

    /// One `secure_submit` destination, as the parsers hand it back.
    pub(super) fn target(capability: &str, action: &str) -> node::SecureSubmitTarget {
        let action = shared::SecureAction::from_pair(capability, action).expect("a routed test target");
        node::SecureSubmitTarget { action, name: None }
    }

    /// A focused field as [`App::focus_secure_submit`] stores one: a destination *and* the instance
    /// id of the surface it was declared on.
    pub(super) fn field(surface_id: &str, capability: &str, action: &str) -> FocusedField {
        FocusedField {
            surface_id: surface_id.to_string(),
            id: layout::scene::NodeId::test(1),
            target: target(capability, action),
        }
    }

    /// A `textfield` node carrying whatever the config wrote under `secure_submit`; `None` writes
    /// nothing, since `secure_submit` is optional even on a masked field.
    pub(in crate::wayland) fn textfield(lua: &Lua, secure_submit: Option<Value>) -> layout::ResolvedNode {
        let mut node = hit_node(lua, "textfield", (0.0, 0.0, 40.0, 24.0), false);
        if let Some(value) = secure_submit {
            std::rc::Rc::make_mut(&mut node.properties).insert("secure_submit", value);
        }
        // Re-derived rather than hand-written, because `layout::secure_submit` reads the parsed
        // style now and `Scene::apply` is what fills it in production: a fixture that set it by
        // hand could declare a destination the parser would never have found.
        node.paint = node::paint_style(node.kind, &node.properties).unwrap();
        node
    }

    /// `node` with one more property written, its style re-derived like [`textfield`]'s.
    pub(in crate::wayland) fn with_property(
        mut node: layout::ResolvedNode,
        key: &'static str,
        value: Value,
    ) -> layout::ResolvedNode {
        std::rc::Rc::make_mut(&mut node.properties).insert(key, value);
        node.paint = node::paint_style(node.kind, &node.properties).unwrap();
        node
    }

    /// A named `on_click` control, so a keyboard-focusable one.
    pub(in crate::wayland) fn button(lua: &Lua) -> layout::ResolvedNode {
        let on_click = lua.create_function(|_, ()| Ok(())).unwrap();
        let node =
            with_property(hit_node(lua, "rect", (0.0, 0.0, 9.0, 9.0), false), "on_click", Value::Function(on_click));
        with_property(node, "accessible_name", Value::String(lua.create_string("Go").unwrap()))
    }

    #[test]
    fn a_disabled_field_takes_no_focus_of_either_kind() {
        let lua = Lua::new();
        let root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 32.0), false);
        let plain = with_property(plain_textfield(&lua), "disabled", Value::Boolean(true));
        assert!(focused_field(&[&root, &plain]).is_none());
        let secure = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        let (id, target) = (secure.id, target("lock", "authenticate"));
        let secure = with_property(secure, "disabled", Value::Boolean(true));
        assert!(focused_field(&[&root, &secure]).is_none());
        let tree = tree_with(&lua, vec![secure]);
        assert_eq!(sole_secure_submit(&tree), None, "a disabled prompt is not the scope's destination");
        assert_eq!(focus::secure_target_at(&tree, id), None);
        assert_eq!(focus::secure_id(&tree, &target), None);
    }

    pub(in crate::wayland) fn secure_submit_table(lua: &Lua, capability: &str, action: &str) -> Value {
        let table = lua.create_table().unwrap();
        table.set("capability", capability).unwrap();
        table.set("action", action).unwrap();
        Value::Table(table)
    }

    /// A `textfield` carrying `on_submit`, the plain half's minimum for being worth focusing.
    pub(in crate::wayland) fn plain_textfield(lua: &Lua) -> layout::ResolvedNode {
        let on_submit = lua.create_function(|_, _text: String| Ok(())).unwrap();
        with_property(textfield(lua, None), "on_submit", Value::Function(on_submit))
    }

    pub(in crate::wayland) fn draft(id: u64, buffer: &str) -> FocusedTextField {
        FocusedTextField {
            surface_id: "calendar@eDP-1".to_string(),
            id: layout::scene::NodeId::test(id),
            selection: (buffer.len(), buffer.len()),
            buffer: buffer.to_string(),
            history: EditHistory::default(),
            typing: false,
            selecting: false,
            span: Default::default(),
            click: None,
            goal_x: None,
            upstream: false,
            callbacks: PlainCallbacks::default(),
            escape: Escape::Clear,
        }
    }

    /// A `secure_submit` beats a callback on the same node, and it has to: the masked path is the
    /// one that keeps bytes out of the Lua VM (ADR-0005), so a field declaring both must not have
    /// its keystrokes handed to a config.
    #[test]
    fn a_field_declaring_both_a_destination_and_a_callback_stays_masked() {
        let lua = Lua::new();
        let secure_submit = secure_submit_table(&lua, "lock", "authenticate");
        let field = with_property(plain_textfield(&lua), "secure_submit", secure_submit);
        let root = hit_node(&lua, "panel", (0.0, 0.0, 100.0, 32.0), false);
        assert!(matches!(focused_field(&[&root, &field]), Some(FieldTarget::Masked { .. })));
    }

    /// A scene `lock` tree with a password field somewhere under its root.
    pub(super) fn tree_with(lua: &Lua, fields: Vec<layout::ResolvedNode>) -> layout::ResolvedNode {
        let mut root = hit_node(lua, "column", (0.0, 0.0, 1920.0, 1080.0), false);
        let mut inner = hit_node(lua, "column", (0.0, 0.0, 360.0, 200.0), false);
        inner.children = fields;
        root.children = vec![hit_node(lua, "label", (0.0, 0.0, 100.0, 20.0), false), inner];
        root
    }

    #[test]
    fn a_hidden_secure_submit_field_neither_takes_the_keyboard_nor_hides_the_shown_one() {
        // A surface can declare several prompts and show one at a time. A hidden secure field, such
        // as a network password field waiting on `password_ssid`, must not be the scope's sole
        // destination: it would swallow keys meant for what is shown and keep an `autofocus` plain
        // field beside it from arming.
        let lua = Lua::new();
        let mut hidden = textfield(&lua, Some(secure_submit_table(&lua, "network", "connect")));
        hidden.visible = false;
        let mut leaving = textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate")));
        leaving.leaving = true;
        let shown = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        let tree = tree_with(&lua, vec![hidden, leaving, shown]);

        assert_eq!(
            sole_secure_submit(&tree),
            Some(target("lock", "authenticate")),
            "the one field a key can arrive at is the sole one, whatever the hidden siblings declare"
        );
        // The unfiltered reading still sees all three, because that is the one capability startup
        // wants: a prompt has to register its agent before the capability can ask it for anything.
        assert_eq!(crate::layout::secure_submit::secure_submit_targets(&tree).len(), 3);
    }

    #[test]
    fn the_lock_admission_guard_and_the_keyboard_focus_rule_are_one_predicate() {
        let lua = Lua::new();
        let typable = tree_with(&lua, vec![textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")))]);
        assert!(tree_can_authenticate(&typable));
        assert_eq!(sole_secure_submit(&typable), Some(target("lock", "authenticate")));

        let two_fields = tree_with(
            &lua,
            vec![
                textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate"))),
                textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate"))),
            ],
        );
        assert!(!tree_can_authenticate(&two_fields), "a lock the keyboard cannot arm must not be granted the lock");
        assert_eq!(sole_secure_submit(&two_fields), None);

        // One field, but pointed somewhere the Supervisor does not route an unlock through.
        let wrong_destination =
            tree_with(&lua, vec![textfield(&lua, Some(secure_submit_table(&lua, "polkit", "authenticate")))]);
        assert!(!tree_can_authenticate(&wrong_destination));

        // A field with no destination is not a candidate either -- it names nowhere to send to.
        let bare = tree_with(&lua, vec![textfield(&lua, None)]);
        assert_eq!(sole_secure_submit(&bare), None);
    }

    pub(in crate::wayland::input) fn key(keysym: Keysym, utf8: Option<&str>) -> KeyEvent {
        KeyEvent { time: 0, raw_code: 0, keysym, utf8: utf8.map(str::to_string) }
    }

    #[test]
    fn key_action_maps_a_secure_fields_keys_and_never_a_control_character() {
        for (keysym, utf8, repeat, expected) in [
            (Keysym::a, Some("a"), false, KeyAction::Append("a")),
            (Keysym::Return, Some("\r"), false, KeyAction::Submit),
            (Keysym::KP_Enter, Some("\r"), false, KeyAction::Submit),
            (Keysym::BackSpace, Some("\u{8}"), false, KeyAction::Erase(Motion::Left)),
            (Keysym::Tab, Some("\t"), false, KeyAction::Ignore),
            (Keysym::Shift_L, None, false, KeyAction::Ignore),
            (Keysym::Control_L, Some("\u{1b}"), false, KeyAction::Ignore),
            (Keysym::Escape, Some("\u{1b}"), false, KeyAction::Clear),
            (Keysym::Escape, Some("\u{1b}"), true, KeyAction::Ignore),
            (Keysym::Return, Some("\r"), true, KeyAction::Ignore),
            (Keysym::BackSpace, Some("\u{8}"), true, KeyAction::Erase(Motion::Left)),
            (Keysym::a, Some("a"), true, KeyAction::Append("a")),
        ] {
            assert_eq!(key_action(&key(keysym, utf8), repeat, false, false), expected, "{keysym:?} repeat={repeat}");
        }
    }

    /// ADR-0238 decision 2: only a letter outside the Latin script falls back to the physical key.
    /// Punctuation, dead keys and accented Latin letters are what that position types, not a chord.
    #[test]
    fn only_a_non_latin_letter_takes_the_chord_of_its_physical_key() {
        use crate::lua::focus::FieldAction::{Copy, Cut, Paste};
        let check = |name: &str, keysym: Keysym, raw_code, want: (KeyAction<'static>, Option<_>)| {
            let event = KeyEvent { raw_code, ..key(keysym, None) };
            assert_eq!((key_action(&event, false, true, false), clipboard_chord(&event, false)), want, "{name}");
        };
        // QWERTY's A, Z, Y, X, C, V positions.
        let want = [
            (KeyAction::SelectAll, None),
            (KeyAction::Undo, None),
            (KeyAction::Redo, None),
            (KeyAction::Ignore, Some(Cut)),
            (KeyAction::Ignore, Some(Copy)),
            (KeyAction::Ignore, Some(Paste)),
        ];
        let codes = [30, 44, 21, 45, 46, 47];
        for (layout, letters) in [("russian", "фянчсм"), ("greek", "αζυχψω"), ("arabic", "شئغءؤر")] {
            for ((letter, raw_code), want) in letters.chars().zip(codes).zip(want) {
                check(&format!("{layout} {letter}"), Keysym::from_char(letter), raw_code, want);
            }
        }
        let none = (KeyAction::Ignore, None);
        for (name, keysym, raw_code) in [
            ("Bépo .", Keysym::period, 47),
            ("Dvorak ;", Keysym::semicolon, 44),
            ("Bépo à", Keysym::agrave, 44),
            ("Bépo dead ^", Keysym::dead_circumflex, 21),
            ("Bépo é", Keysym::eacute, 30),
            ("digit", Keysym::_1, 46),
        ] {
            check(name, keysym, raw_code, none);
        }
    }
}
