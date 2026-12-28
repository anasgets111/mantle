//! Plain `textfield`s: the draft and selection a key edits, the caret's blink, and the edits
//! delivered to Lua (ADR-0092).

use shared::{debug, warn};

use super::edit::{PlainEdit, field_took, fit_to_limit, ime_change, ime_commit, limited_append};
use super::*;
use crate::lua::call_logged;
use crate::lua::focus::FieldAction;

/// The node `id`'s `initial_text` now, `""` when unset or gone.
pub(super) fn initial_text_of(
    tree: Option<&layout::ResolvedNode>,
    id: layout::scene::NodeId,
    lua: &mlua::Lua,
) -> String {
    let path = tree.and_then(|tree| layout::hit::path_to_node(tree, id));
    path.and_then(|path| path.last().map(|node| node.current_initial_text(lua))).unwrap_or_default()
}

/// The `focus_target` name of `field` when it is focused, takes keys and (if `need_selection`) has
/// text selected: the one field `has_selection` and the handle's actions mean.
fn focus_holder(
    field: Option<&FocusedTextField>,
    takes_keys: bool,
    need_selection: bool,
    name_of: impl Fn(&FocusedTextField) -> Option<String>,
) -> Option<String> {
    field.filter(|field| takes_keys && (!need_selection || field.selection.0 != field.selection.1)).and_then(name_of)
}

/// Plain fields passing `matches`, in document order, hidden and disabled ones too.
fn plain_fields<'a>(
    tree: &'a layout::ResolvedNode,
    matches: impl Fn(&layout::ResolvedNode) -> bool + 'a,
) -> impl Iterator<Item = layout::scene::NodeId> + 'a {
    let mut stack = vec![tree];
    std::iter::from_fn(move || {
        while let Some(node) = stack.pop() {
            if node.leaving {
                continue;
            }
            stack.extend(node.content_children().rev());
            if node.kind == "textfield"
                && matches(node)
                && let Some(FieldTarget::Plain { id, .. }) = field_target(&[node], true)
            {
                return Some(id);
            }
        }
        None
    })
}

/// Whether a field on a live surface can no longer hold focus: its node is gone or disabled.
fn field_unusable(tree: Option<&layout::ResolvedNode>, id: layout::scene::NodeId) -> bool {
    let Some(tree) = tree else { return true };
    match layout::hit::path_to_node(tree, id) {
        Some(path) => path.last().is_some_and(|node| node.is_disabled_field()),
        // Hidden is still there; only a node gone from the tree is unusable.
        None => !layout::hit::contains_node(tree, id),
    }
}

type Parked = std::collections::HashMap<(String, layout::scene::NodeId), (String, (usize, usize))>;

/// The one rule for a parked draft: non-empty text is kept with its selection, empty drops it.
fn park(parked: &mut Parked, surface_id: &str, id: layout::scene::NodeId, text: &str, selection: (usize, usize)) {
    let key = (surface_id.to_owned(), id);
    if text.is_empty() {
        parked.remove(&key);
    } else {
        parked.insert(key, (text.to_owned(), selection));
    }
}

/// Moves focus from `old` to `next`: `old`'s text is parked unless `next` is that same field, and
/// `next` takes back what it parked. Only plain fields get here, so no secret is ever held.
fn swap_drafts(parked: &mut Parked, old: Option<&FocusedTextField>, next: Option<&mut FocusedTextField>) {
    if let Some(old) =
        old.filter(|old| next.as_ref().is_none_or(|next| (&old.surface_id, old.id) != (&next.surface_id, next.id)))
    {
        park(parked, &old.surface_id, old.id, &old.buffer, old.selection);
    }
    let Some(next) = next else { return };
    if let Some((buffer, selection)) = parked.remove(&(next.surface_id.clone(), next.id))
        && next.buffer.is_empty()
    {
        (next.buffer, next.selection) = (buffer, selection);
    }
}

/// Replaces the draft of `(surface_id, id)`: in place when it is the focused field, else in the
/// parked map. Returns whether the focused field took it.
fn store_draft(
    parked: &mut Parked,
    focused: Option<&mut FocusedTextField>,
    surface_id: &str,
    id: layout::scene::NodeId,
    text: &str,
) -> bool {
    let end = (text.len(), text.len());
    if let Some(field) = focused.filter(|field| field.surface_id == surface_id && field.id == id) {
        (field.buffer, field.selection, field.goal_x, field.upstream) = (text.to_owned(), end, None, false);
        field.history.clear();
        return true;
    }
    park(parked, surface_id, id, text, end);
    false
}

/// A parked draft lives only as long as its node and surface.
fn forget_gone_drafts(parked: &mut Parked, alive: impl Fn(&str, layout::scene::NodeId) -> bool) {
    parked.retain(|(surface_id, id), _| alive(surface_id, *id));
}

pub(super) fn requested_focus(
    surface_id: String,
    target: FieldTarget,
    previous: Option<&FocusedTextField>,
) -> FocusedTextField {
    let FieldTarget::Plain { id, callbacks, escape } = target else {
        unreachable!("requested_focus takes plain targets")
    };
    let retained = previous.filter(|field| field.surface_id == surface_id && field.id == id);
    let (buffer, selection) = retained.map_or((String::new(), (0, 0)), |field| (field.buffer.clone(), field.selection));
    FocusedTextField {
        surface_id,
        id,
        buffer,
        selection,
        history: EditHistory::default(),
        typing: true,
        selecting: false,
        span: Default::default(),
        click: None,
        goal_x: None,
        upstream: false,
        callbacks,
        escape,
    }
}

/// Re-reads `field`'s callbacks and `escape` from its node in `tree`: a rebuild or reload hands the
/// node new closures, and the copy taken at focus would run the old ones. A node not found, hidden
/// or gone, keeps the copy for [`App::prune_text_field_focus`] to judge; one turned masked answers
/// `false` with none left, since its plain focus must go before a key reaches Lua (ADR-0005).
fn refresh_callbacks(field: &mut FocusedTextField, tree: Option<&layout::ResolvedNode>) -> bool {
    let Some(path) = tree.and_then(|tree| layout::hit::path_to_node(tree, field.id)) else { return true };
    let live = field_target(&path, true);
    let masked = matches!(live, Some(FieldTarget::Masked { .. }));
    field.callbacks = PlainCallbacks::default();
    if let Some(FieldTarget::Plain { callbacks, escape, .. }) = live {
        (field.callbacks, field.escape) = (callbacks, escape);
    }
    !masked
}

/// Whether a plain field takes the keys arriving now. A masked field armed anywhere in scope takes
/// them all: `apply_key` offers a key to both focuses, so a password prompt revealed over a typing
/// field would otherwise send every character through its `on_change` into Lua (ADR-0005). The
/// draft survives, as when the surface loses the keyboard (ADR-0108).
fn plain_field_takes_keys(typing: bool, its_surface_is_in_scope: bool, a_masked_field_is_armed: bool) -> bool {
    typing && its_surface_is_in_scope && !a_masked_field_is_armed
}

/// Delivers one plain-field edit's callbacks in the order a config can rely on (ADR-0189), with
/// `on_cancel` told whether the Escape it reports cleared any text.
///
/// `on_submit` goes before `on_change`: a submit clears the buffer, and the `on_change("")` that
/// reports it would otherwise reach a config first, so a list deriving its selection from the query
/// would submit the first unfiltered row. Free so tests can use recording closures without an `App`.
fn deliver_plain_edit(lua: &Lua, surface_id: &str, edit: PlainEdit, text: String, callbacks: PlainCallbacks) {
    let PlainCallbacks { on_change, on_submit, on_cancel } = callbacks;
    crate::lua::focus::begin_callback(lua, surface_id, true);
    if edit.submitted
        && let Some(on_submit) = on_submit
    {
        call_logged(&on_submit, text.clone(), format_args!("{surface_id}: on_submit"));
    }
    if edit.changed
        && let Some(on_change) = on_change
    {
        let text = if edit.submitted { String::new() } else { text };
        call_logged(&on_change, text, format_args!("{surface_id}: on_change"));
    }
    // `edit.changed` is the one thing a config cannot work out for itself: the autofocus arm fires
    // `on_change("")` too, so counting empty changes cannot tell a cleared field from an opened one.
    if edit.cancelled
        && let Some(on_cancel) = on_cancel
    {
        call_logged(&on_cancel, edit.changed, format_args!("{surface_id}: on_cancel"));
    }
    crate::lua::focus::end_callback(lua);
}

/// The caret's phase `elapsed` after the last input, and when it next flips, both measured from
/// that input. On for the first half of each cycle, then on for good once `timeout` passes, so an
/// idle focused field arms no wake.
fn caret_phase(
    blink: Option<(std::time::Duration, std::time::Duration)>,
    elapsed: std::time::Duration,
) -> (bool, Option<std::time::Duration>) {
    let Some((half, timeout)) = blink else { return (true, None) };
    if elapsed >= timeout {
        return (true, None);
    }
    let flips = elapsed.as_millis() / half.as_millis();
    let next = u32::try_from(flips + 1).ok().map(|n| (half * n).min(timeout));
    (flips.is_multiple_of(2), next)
}

impl App {
    /// A pointer press already stopped typing. Apply the callback's `:request()` after its state has
    /// resolved, before autofocus and repaint, so a newly shown field or control can receive the next key.
    pub(in crate::wayland) fn apply_focus_request(&mut self) {
        let Some(crate::lua::focus::Request { surface: surface_id, name, ring }) =
            crate::lua::focus::take_request(self.client.lua())
        else {
            return;
        };
        // The callback may have hidden the prompt that holds the keys; one still shown keeps them.
        self.prune_secure_focus_after_resolve();
        if !self.keyboard_focus_scope().contains(&surface_id)
            || !self.surface_is_live(&surface_id)
            || self.focus.secure.is_some()
        {
            return;
        }
        let Some(tree) = self.client.scene().surface(&surface_id) else { return };
        let Some(control) =
            super::focus::first_focusable(&surface_id, tree, |node| node.focus_target().as_deref() == Some(&*name))
        else {
            return;
        };
        self.focus_control(Some(control));
        self.set_focus_visible(ring);
    }

    /// Applies `focus_target(name):set_text` to the fields bound to `name`, hidden ones too: the
    /// focused one is rewritten in place, any other has its parked draft replaced (or dropped for `""`).
    pub(in crate::wayland) fn apply_text_requests(&mut self) {
        for (name, text) in crate::lua::focus::take_texts(self.client.lua()) {
            let named = |node: &layout::ResolvedNode| node.focus_target().as_deref() == Some(&*name);
            let hits: Vec<_> = self
                .client
                .scene()
                .surfaces()
                .flat_map(|(surface_id, tree)| plain_fields(tree, named).map(move |id| (surface_id.to_string(), id)))
                .collect();
            for (surface_id, id) in hits {
                if crate::lua::focus::refuses(&text, self.field_multiline(&surface_id, id).is_some()) {
                    warn!("{surface_id}: a single-line field refuses focus_target(\"{name}\"):set_text's newline");
                    continue;
                }
                // A seed still waiting for the surface is older than this.
                self.focus.pending_seeds.retain(|(seeded, _)| *seeded != id);
                self.set_draft(&surface_id, id, &text);
            }
        }
    }

    /// The `focus_target` name of the textfield `field` is.
    fn field_focus_name(&self, field: &FocusedTextField) -> Option<String> {
        let path = layout::hit::path_to_node(self.client.scene().surface(&field.surface_id)?, field.id)?;
        path.last()?.focus_target()
    }

    fn holder(&self, need_selection: bool) -> Option<String> {
        let field = self.focus.text_field.as_ref();
        let takes_keys = field.is_some_and(|field| self.text_field_takes_keys(field));
        focus_holder(field, takes_keys, need_selection, |field| self.field_focus_name(field))
    }

    /// The action a chord or a `focus_target` method asks for, on the focused plain field; a cut or
    /// copy needs the serial of the key or pointer event that caused it.
    pub(in crate::wayland) fn run_field_action(&mut self, action: FieldAction, serial: Option<u32>) {
        match (action, serial) {
            (FieldAction::Cut, Some(serial)) => self.cut_selection(serial),
            (FieldAction::Copy, Some(serial)) => {
                self.copy_selection(serial);
            }
            (FieldAction::Cut | FieldAction::Copy, None) => {
                debug!("{action:?} dropped: no key press or pointer click this turn to copy with");
            }
            (FieldAction::Paste, _) => self.start_paste(),
            (FieldAction::SelectAll, _) => {
                self.apply_plain_action_inner(KeyAction::SelectAll, None, false);
            }
        }
    }

    /// Applies `focus_target(name):cut/copy/paste/select_all` to the field that holds the keyboard
    /// now and is bound to `name`; any other is left alone.
    pub(in crate::wayland) fn apply_field_actions(&mut self) {
        let serial = self.input_serial.as_ref().map(|armed| armed.serial).or(self.key_serial);
        for (name, action) in crate::lua::focus::take_actions(self.client.lua()) {
            self.prune_text_field_focus();
            if self.holder(false).as_deref() == Some(&*name) {
                self.run_field_action(action, serial);
            }
        }
    }

    /// Writes the `has_selection` signals from the field that holds the keyboard.
    pub(in crate::wayland) fn sync_selection(&self) {
        crate::lua::signal::write_selection(self.client.lua(), self.holder(true).as_deref());
    }

    /// Seeds the draft of each field created since the last turn with its `initial_text`, through
    /// the same path as `set_text`. A field whose surface is not live yet waits; a gone one is dropped.
    pub(in crate::wayland) fn apply_seeds(&mut self) {
        self.focus.pending_seeds.extend(self.client.take_seeds());
        for (id, text) in std::mem::take(&mut self.focus.pending_seeds) {
            let surface = self
                .client
                .scene()
                .surfaces()
                .find(|(_, tree)| layout::hit::contains_node(tree, id))
                .map(|(surface_id, _)| surface_id.to_string());
            match surface {
                Some(surface_id) if self.surface_is_live(&surface_id) => self.set_draft(&surface_id, id, &text),
                Some(_) => self.focus.pending_seeds.push((id, text)),
                None => {}
            }
        }
    }

    /// The `max_length` of the node `(surface_id, id)`, if it is a field that sets one.
    pub(in crate::wayland) fn field_max_length(&self, surface_id: &str, id: layout::scene::NodeId) -> Option<usize> {
        let path = layout::hit::path_to_node(self.client.scene().surface(surface_id)?, id)?;
        match path.last()?.paint.as_ref()? {
            node::PaintStyle::TextField { max_length, .. } => *max_length,
            _ => None,
        }
    }

    pub(super) fn set_draft(&mut self, surface_id: &str, id: layout::scene::NodeId, text: &str) {
        let text = fit_to_limit(text, self.field_max_length(surface_id, id), 0);
        if store_draft(&mut self.focus.parked_drafts, self.focus.text_field.as_mut(), surface_id, id, text) {
            self.cancel_text_input_composition();
            self.text_input.note_other_change();
            self.field_edits = self.field_edits.wrapping_add(1);
        }
        self.mark_field_input_changed(surface_id);
        self.fit_field(surface_id, id);
    }

    pub(super) fn caret_on(&self, now: std::time::Instant) -> bool {
        caret_phase(self.caret_blink, now.saturating_duration_since(self.caret_epoch)).0
    }

    /// The next phase flip while a field that takes keys is blinking, for the poll timeout.
    /// ponytail: an empty draft arms none, since it shows its placeholder and no caret (ADR-0135);
    /// the rare field with no placeholder keeps a steady caret until the first key.
    pub(in crate::wayland) fn next_caret_deadline(&self) -> Option<std::time::Instant> {
        self.focus.text_field.as_ref().filter(|field| !field.buffer.is_empty() && self.text_field_takes_keys(field))?;
        let elapsed = std::time::Instant::now().saturating_duration_since(self.caret_epoch);
        caret_phase(self.caret_blink, elapsed).1.map(|flip| self.caret_epoch + flip)
    }

    /// Queues the focused field's surface when the phase changed since it was last queued.
    pub(in crate::wayland) fn repaint_caret_if_it_flipped(&mut self) {
        let on = self.caret_on(std::time::Instant::now());
        if on == self.caret_painted_on {
            return;
        }
        self.caret_painted_on = on;
        if let Some(id) = self.focus.text_field.as_ref().map(|field| field.surface_id.clone())
            && !self.field_input_surfaces.contains(&id)
        {
            self.field_input_surfaces.push(id);
        }
    }

    /// Every write to `focus.text_field`, funnelled the way [`App::focus_secure_submit`] is --
    /// for repainting rather than for scrubbing. There is no secret here to zeroize; what the two
    /// share is that the field they leave must stop drawing a caret and the field they arrive at
    /// must start.
    pub(in crate::wayland::input) fn focus_text_field(&mut self, mut next: Option<FocusedTextField>) {
        if self.focus.text_field.is_none() && next.is_none() {
            return;
        }
        // A field whose node is gone has nowhere to show its draft, so it is not parked.
        let scene = self.client.scene();
        let alive =
            self.focus.text_field.as_ref().filter(|old| {
                scene.surface(&old.surface_id).is_some_and(|tree| layout::hit::contains_node(tree, old.id))
            });
        let left = alive.map(|old| (old.surface_id.clone(), old.id)).filter(|(surface_id, id)| {
            let scope = self.keyboard_focus_scope();
            next.as_ref().is_none_or(|next| next.id != *id)
                && super::focus::autofocus_in_scope(&self.scoped_trees(&scope))
                    .is_some_and(|control| (&control.surface_id, control.id) == (surface_id, *id))
        });
        swap_drafts(&mut self.focus.parked_drafts, alive, next.as_mut());
        if left.is_some() {
            self.focus.left_autofocus = left;
        }
        self.mark_focused_text_field_changed();
        if let Some(ref next_field) = next {
            self.mark_field_input_changed(&next_field.surface_id);
        }
        let moved = self.focus.text_field.as_ref().zip(next.as_ref()).is_some_and(|(old, next)| {
            old.surface_id == next.surface_id && old.id == next.id && old.selection != next.selection
        });
        self.focus.text_field = next;
        if self.focus.text_field.as_ref().is_some_and(|field| field.typing) && self.focus.held_secure.take().is_some() {
            self.repeating = None;
        }
        self.invalidate_text_input_focus();
        if moved {
            self.text_input.note_other_change();
        }
        if let Some(field) = self.focus.text_field.as_mut().filter(|field| !field.typing) {
            field.history.clear();
        }
        self.fit_focused_field();
    }

    /// After a pass, a focused field that became disabled or whose node left a live surface gives
    /// up focus; a surface merely not live keeps its draft (see [`App::prune_text_field_focus`]).
    pub(in crate::wayland) fn drop_unusable_text_field_focus(&mut self) {
        let Some(field) = self.focus.text_field.as_ref() else { return };
        if self.surface_is_live(&field.surface_id)
            && field_unusable(self.client.scene().surface(&field.surface_id), field.id)
        {
            self.focus_text_field(None);
        }
    }

    /// [`App::prune_secure_focus`]'s counterpart: drops a focused field or parked draft whose node or
    /// surface is gone, or a focused field whose node turned masked. Losing the keyboard is no reason:
    /// the draft stays and takes no keys until it is back (ADR-0108, [`App::text_field_takes_keys`]).
    pub(in crate::wayland::input) fn prune_text_field_focus(&mut self) {
        let scene = self.client.scene();
        let mut parked = std::mem::take(&mut self.focus.parked_drafts);
        let alive = |surface_id: &str, id| {
            self.surface_is_live(surface_id)
                && scene.surface(surface_id).is_some_and(|tree| layout::hit::contains_node(tree, id))
        };
        let focused_alive = self.focus.text_field.as_ref().map(|field| alive(&field.surface_id, field.id));
        // A cancelled field in a popup that closed leaves the scope, so `arm_autofocus` cannot end its hold.
        let cancelled_gone =
            self.focus.cancelled_field.as_ref().is_some_and(|(surface_id, id)| !alive(surface_id, *id));
        forget_gone_drafts(&mut parked, alive);
        self.focus.parked_drafts = parked;
        self.focus.cancelled_field.take_if(|_| cancelled_gone);
        let plain = |field: &mut FocusedTextField| refresh_callbacks(field, scene.surface(&field.surface_id));
        if focused_alive != Some(false) && self.focus.text_field.as_mut().is_none_or(plain) {
            return;
        }
        debug!(2; "the focused textfield is gone; dropping what was typed");
        self.focus_text_field(None);
    }

    /// Whether a key arriving now belongs to `field`: it was focused, by a press or otherwise, and its
    /// surface is one the keyboard is on (ADR-0108). The same question decides the caret, so what is
    /// drawn as live is what a key would land in.
    pub(in crate::wayland::input) fn text_field_takes_keys(&self, field: &FocusedTextField) -> bool {
        plain_field_takes_keys(
            field.typing,
            self.keyboard_focus_scope().contains(&field.surface_id),
            self.focus.secure_claims_keys(),
        )
    }

    /// Apply one plain `textfield` key (ADR-0092). Callbacks receive whole text, not
    /// deltas: state bindings want the snapshot, and reassembling deltas is caller work. Submit
    /// leaves the field focused and empty. Escape clears; without `on_cancel`, focus stays because
    /// config cannot observe focus and a silent key stop has no visible signal. With `on_cancel`,
    /// drop focus first, then call it (ADR-0102), so a callback changing the surface finds no stale
    /// focus.
    /// Whether the field took the key; one it does not use bubbles to `on_key`.
    pub(super) fn apply_plain_key(&mut self, event: &KeyEvent, repeat: bool) -> bool {
        let action = self.field_key_action(event, repeat);
        if matches!(action, KeyAction::Append(_)) && self.text_input.owns_text() {
            return true;
        }
        // A key the field does not use, such as the arrow that moves a launcher's selection, ends the typing run.
        if matches!(action, KeyAction::Ignore)
            && !event.keysym.is_modifier_key()
            && let Some(field) = self.focus.text_field.as_mut()
        {
            field.history.break_typing();
        }
        let mut composing = false;
        if matches!(action, KeyAction::Clear) {
            composing = self.focus.text_field.as_ref().is_some_and(|field| {
                self.text_field_takes_keys(field) && self.text_input.composing(&field.surface_id, field.id).is_some()
            });
            self.cancel_text_input_composition();
        }
        self.apply_plain_action_inner(action, None, true) || composing
    }

    pub(in crate::wayland::input) fn apply_ime_edit(&mut self, delete: (u32, u32), commit: Option<&str>) {
        let Some(field) = self.focus.text_field.as_ref().filter(|field| self.text_field_takes_keys(field)) else {
            return;
        };
        let multiline = self.field_multiline(&field.surface_id, field.id).is_some();
        let commit = match commit.map(|text| ime_commit(text, multiline)) {
            Some(None) => return,
            commit => commit.flatten(),
        };
        let Some((range, text)) = ime_change(&field.buffer, field.selection, delete, commit.as_deref()) else { return };
        if let Some(text) = text {
            self.apply_plain_action_inner(KeyAction::Append(text), Some(range), false);
        } else if let Some(field) = self.focus.text_field.as_mut() {
            let edit = field.delete_surrounding(range);
            self.finish_plain_edit(edit, false);
        }
    }

    pub(in crate::wayland::input) fn apply_plain_action_inner(
        &mut self,
        action: KeyAction<'_>,
        ime_range: Option<(usize, usize)>,
        from_key: bool,
    ) -> bool {
        if !self.focus.text_field.as_ref().is_some_and(|field| self.text_field_takes_keys(field)) {
            return false;
        }
        // Read before the borrow below: shift turns a caret motion into a selection.
        let shift = self.held.shift;
        let action = self.resolve_row_motion(action);
        let Some(field) = self.focus.text_field.as_ref() else {
            return false;
        };
        let mut cut = false;
        let action = match action {
            KeyAction::Append(text) => {
                let limited = limited_append(
                    &field.buffer,
                    ime_range.unwrap_or(field.selection),
                    text,
                    self.field_max_length(&field.surface_id, field.id),
                );
                cut = !matches!(limited, KeyAction::Append(t) if t == text);
                limited
            }
            action => action,
        };
        // A cut commit leaves the input method believing all of it landed; resend the surrounding text.
        if cut && ime_range.is_some() {
            self.text_input.note_other_change();
        }
        let Some(field) = self.focus.text_field.as_mut() else {
            return false;
        };
        let edit = field.edit(action, shift, ime_range, from_key);
        let taken = field_took(action, &edit);
        self.finish_plain_edit(edit, ime_range.is_none());
        taken
    }

    fn finish_plain_edit(&mut self, edit: PlainEdit, local: bool) {
        if edit == PlainEdit::default() {
            return;
        }
        if local && (edit.changed || edit.moved) {
            self.text_input.note_other_change();
        }
        // A caret move repaints and tells the config nothing: no text changed.
        if edit.moved {
            self.mark_focused_text_field_changed();
            self.fit_focused_field();
            return;
        }
        // Clone before callbacks can write a signal and re-resolve the scene.
        let Some(field) = self.focus.text_field.as_mut() else { return };
        if !refresh_callbacks(field, self.client.scene().surface(&field.surface_id)) {
            self.focus_text_field(None);
            return;
        }
        let (text, callbacks, surface_id, field_id) =
            (field.buffer.clone(), field.callbacks.clone(), field.surface_id.clone(), field.id);
        // A passed-up key changes neither text nor caret, so it needs no repaint.
        if edit.passed {
            return;
        }
        if edit.submitted {
            // Empty before the callback can open a popup or re-resolve the scene.
            if let Some(field) = self.focus.text_field.as_mut() {
                field.buffer.clear();
                field.selection = (0, 0);
            }
        }
        if edit.cancelled {
            self.focus_text_field(None);
            self.set_control_focus(None);
            self.focus.cancelled_field = Some((surface_id.clone(), field_id));
        }
        // `focus_text_field(None)` above already repainted a cancelled field's surface.
        self.mark_focused_text_field_changed();
        if edit.changed {
            self.fit_field(&surface_id, field_id);
        }
        deliver_plain_edit(self.client.lua(), &surface_id, edit, text, callbacks);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{draft, key, plain_textfield, secure_submit_table, textfield, tree_with, with_property};
    use super::*;

    #[test]
    fn ctrl_z_shift_z_and_y_are_plain_history_keys() {
        assert_eq!(key_action(&key(Keysym::z, Some("z")), false, true, false), KeyAction::Undo);
        assert_eq!(key_action(&key(Keysym::Z, Some("Z")), false, true, true), KeyAction::Redo);
        assert_eq!(key_action(&key(Keysym::y, Some("y")), false, true, false), KeyAction::Redo);
        assert_eq!(key_action(&key(Keysym::z, Some("z")), true, true, false), KeyAction::Ignore);
    }

    /// GTK's default: 600 ms on, 600 ms off, solid from 10 s on, and an idle field arms no wake.
    #[test]
    fn the_caret_blinks_in_half_cycles_then_holds_on_past_the_timeout() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        let blink = Some((ms(600), Duration::from_secs(10)));
        assert_eq!(caret_phase(blink, ms(0)), (true, Some(ms(600))));
        assert_eq!(caret_phase(blink, ms(700)), (false, Some(ms(1200))));
        assert_eq!(caret_phase(blink, ms(9_700)), (true, Some(ms(10_000))));
        assert_eq!(caret_phase(blink, ms(10_000)), (true, None));
        assert_eq!(caret_phase(None, ms(700)), (true, None));
    }

    /// W3: a rebuild or reload hands the focused node new closures; the field must run those,
    /// not the ones copied when it took focus.
    #[test]
    fn a_focused_field_takes_its_callbacks_from_the_node_as_it_is_now() {
        let lua = Lua::new();
        let tree = tree_with(&lua, vec![plain_textfield(&lua)]);
        let node = &tree.children[1].children[0];
        let stale = lua.create_function(|_, _: String| Ok(())).unwrap();
        let mut field = FocusedTextField {
            id: node.id,
            callbacks: PlainCallbacks { on_change: Some(stale.clone()), on_submit: Some(stale), on_cancel: None },
            escape: Escape::Pass,
            ..draft(0, "typed")
        };
        assert!(refresh_callbacks(&mut field, Some(&tree)), "a plain node keeps its focus");
        let live = node::fields::textfield::on_submit.read(&node.properties).unwrap();
        assert!(live.is_some() && field.callbacks.on_submit == live, "on_submit is the node's own");
        assert!(field.callbacks.on_change.is_none(), "the node declares no on_change");
        assert_eq!(field.escape, Escape::Clear);

        let other = lua.create_function(|_, _: String| Ok(())).unwrap();
        let rebuilt = tree_with(&lua, vec![with_property(plain_textfield(&lua), "on_change", Value::Function(other))]);
        assert!(refresh_callbacks(&mut field, Some(&rebuilt)), "so does a node not found");
        assert!(field.callbacks.on_submit == live, "a tree without the field's node keeps what it had");
        assert_eq!(field.buffer, "typed", "the draft is not the callbacks' to touch");

        // The node is still there but declares neither callback: Enter must not reach the old one.
        let mut bare = textfield(&lua, None);
        bare.id = field.id;
        refresh_callbacks(&mut field, Some(&tree_with(&lua, vec![bare])));
        assert!(field.callbacks.on_submit.is_none(), "a node that dropped on_submit calls nothing");

        // A signal turned the node masked under a plain focus: typed keys must never reach Lua.
        field.callbacks.on_change = Some(lua.create_function(|_, _: String| Ok(())).unwrap());
        let mut masked = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        masked.id = field.id;
        assert!(
            !refresh_callbacks(&mut field, Some(&tree_with(&lua, vec![masked]))),
            "a node turned masked drops the plain focus"
        );
        assert!(field.callbacks.on_change.is_none(), "and hears no keys through it meanwhile");
    }

    /// A callback that appends `name(text)` to the global `log`.
    fn recorder(lua: &Lua, name: &str) -> Function {
        lua.load(format!("return function(text) log[#log + 1] = '{name}(' .. text .. ')' end")).eval().unwrap()
    }

    fn log(lua: &Lua) -> Vec<String> {
        lua.load("return log").eval().unwrap()
    }

    /// ADR-0189. A submit clears the buffer and reports that clearing through `on_change("")`. If
    /// that lands before `on_submit`, a config reading its own query at submit time sees an empty
    /// one -- which launched the first entry of an unfiltered list instead of the row on screen.
    #[test]
    fn a_submit_reaches_on_submit_before_the_on_change_that_reports_the_clearing() {
        let lua = mlua::Lua::new();
        lua.load("log = {}").exec().unwrap();
        let callbacks = PlainCallbacks {
            on_change: Some(recorder(&lua, "change")),
            on_submit: Some(recorder(&lua, "submit")),
            on_cancel: None,
        };
        let edit = PlainEdit { changed: true, submitted: true, ..PlainEdit::default() };
        deliver_plain_edit(&lua, "launcher@eDP-1", edit, "calc".to_string(), callbacks);
        assert_eq!(
            log(&lua),
            ["submit(calc)", "change()"],
            "submit must carry the text, and the empty change must follow it"
        );
    }

    /// An ordinary keystroke is unaffected: `on_change` carries the text and nothing else fires.
    #[test]
    fn a_plain_keystroke_reports_the_text_through_on_change_alone() {
        let lua = mlua::Lua::new();
        lua.load("log = {}").exec().unwrap();
        let mut field = draft(1, "");
        field.callbacks.on_change = Some(recorder(&lua, "change"));
        // Ignore is the Shift press before a capital: it must not split the run.
        for action in
            [KeyAction::Append("a"), KeyAction::Ignore, KeyAction::Append("B"), KeyAction::Undo, KeyAction::Redo]
        {
            let edit = field.edit(action, false, None, true);
            deliver_plain_edit(&lua, &field.surface_id, edit, field.buffer.clone(), field.callbacks.clone());
        }
        assert_eq!(field.history.undo.len(), 1, "plain typing is one undo step");
        assert!(field.edit(KeyAction::Submit, false, None, true).submitted);
        assert!(field.history.undo.is_empty() && field.history.redo.is_empty());
        assert_eq!(log(&lua), ["change(a)", "change(aB)", "change()", "change(aB)"]);
    }

    #[test]
    fn an_armed_password_prompt_takes_the_keys_away_from_a_plain_field_that_was_typing() {
        // The two focuses are independent and `apply_key` offers a key to both. A password prompt
        // can appear while a plain reply field is already typing, so without this every character
        // of that password would also arrive at the reply field's `on_change`.
        assert!(plain_field_takes_keys(true, true, false));
        assert!(!plain_field_takes_keys(true, true, true), "the password is not also typed into the reply box");
        // Unchanged either way: a field no press chose, and one on a surface the keyboard left.
        assert!(!plain_field_takes_keys(false, true, false));
        assert!(!plain_field_takes_keys(true, false, false));
    }

    #[test]
    fn autofocus_resets_a_typed_draft_to_the_fields_seed_or_empty() {
        let lua = Lua::new();
        let mut seeded = plain_textfield(&lua);
        std::rc::Rc::make_mut(&mut seeded.properties)
            .insert("initial_text", Value::String(lua.create_string("hi").unwrap()));
        let plain = plain_textfield(&lua);
        let (seeded_id, plain_id) = (seeded.id, plain.id);
        let tree = tree_with(&lua, vec![seeded, plain]);
        for (id, expected) in [(seeded_id, "hi"), (plain_id, "")] {
            let mut field = FocusedTextField { id, ..draft(1, "typed") };
            let seed = initial_text_of(Some(&tree), id, &lua);
            assert!(store_draft(&mut Parked::default(), Some(&mut field), "calendar@eDP-1", id, &seed));
            assert_eq!((field.buffer.as_str(), field.selection), (expected, (expected.len(), expected.len())));
        }
    }

    /// The seed of a field whose surface is not live yet waits, and a `set_text` from meanwhile is newer.
    #[test]
    fn text_set_while_opening_a_surface_outlives_the_fields_waiting_seed() {
        let (mut app, _dir, _queue, _mock) = App::test_app_with_wire(
            r#"open = state("open", false)
            return panel { id = "form", layer = "top", output = "TEST", width = 200, height = 40, visible = open,
                child = textfield { width = 100, height = 20, initial_text = "seed", focus_target = focus_target("f"),
                    on_change = function() end } }"#,
        );
        app.client.lua().load(r#"open:set(true) focus_target("f"):set_text("new")"#).exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        for turn in 0..2 {
            app.apply_seeds();
            app.apply_text_requests();
            app.apply_resolved_surface_state();
            let drafts: Vec<_> = app.focus.parked_drafts.values().map(|(text, _)| text.as_str()).collect();
            assert_eq!(drafts, ["new"], "turn {turn}");
        }
        assert!(app.focus.pending_seeds.is_empty());
    }

    #[test]
    fn request_finds_only_a_visible_focusable_field_or_control_and_restores_a_field_caret() {
        use super::super::tests::{button, with_property};
        let lua = Lua::new();
        crate::lua::focus::register(&lua).unwrap();
        let handle = Value::UserData(lua.load("return focus_target('search')").eval().unwrap());
        let mut hidden = plain_textfield(&lua);
        hidden.visible = false;
        std::rc::Rc::make_mut(&mut hidden.properties).insert("focus_target", handle.clone());
        let mut masked = textfield(&lua, Some(secure_submit_table(&lua, "lock", "authenticate")));
        std::rc::Rc::make_mut(&mut masked.properties).insert("focus_target", handle.clone());
        let mut shown = plain_textfield(&lua);
        std::rc::Rc::make_mut(&mut shown.properties).insert("focus_target", handle);
        let id = shown.id;
        let tree = tree_with(&lua, vec![hidden, masked, shown]);
        let requested = |tree: &layout::ResolvedNode, name: &str| {
            let named = |node: &layout::ResolvedNode| node.focus_target().as_deref() == Some(name);
            super::focus::first_focusable("panel@TEST", tree, named)
        };
        assert_eq!(requested(&tree, "search").map(|control| control.id), Some(id));
        assert!(requested(&tree, "missing").is_none());
        let shown_field = || focused_field(&[&tree.children[1].children[2]]).expect("the shown field");

        // A control answers the same handle; a 0x0 one does not.
        let handle = Value::UserData(lua.load("return focus_target('go')").eval().unwrap());
        let shown = with_property(button(&lua), "focus_target", handle.clone());
        let shown_id = shown.id;
        let mut flat = with_property(button(&lua), "focus_target", handle);
        flat.rect.height = 0.0;
        let buttons = tree_with(&lua, vec![flat, shown]);
        assert_eq!(requested(&buttons, "go").map(|control| control.id), Some(shown_id));

        let mut previous =
            FocusedTextField { surface_id: "panel@TEST".into(), id, selection: (2, 4), ..draft(1, "draft") };
        previous.history.record((String::new(), (0, 0)), None);
        let target = shown_field();
        let resumed = requested_focus("panel@TEST".into(), target, Some(&previous));
        assert_eq!((resumed.buffer.as_str(), resumed.selection, resumed.typing), ("draft", (2, 4), true));
        assert!(resumed.history.undo.is_empty(), "a new focus request starts fresh history");
        let target = shown_field();
        let other = requested_focus("other@TEST".into(), target, Some(&previous));
        assert_eq!((other.buffer.as_str(), other.selection), ("", (0, 0)));
        assert!(other.history.undo.is_empty());
        let target = shown_field();
        let fresh_autofocus = requested_focus("panel@TEST".into(), target, None);
        assert!(fresh_autofocus.buffer.is_empty() && fresh_autofocus.history.undo.is_empty());
        let changed = requested_focus(
            "panel@TEST".into(),
            FieldTarget::Plain {
                id: layout::scene::NodeId::test(999),
                callbacks: PlainCallbacks::default(),
                escape: Escape::Clear,
            },
            Some(&previous),
        );
        assert!(changed.buffer.is_empty() && changed.history.undo.is_empty());
    }

    #[test]
    fn a_field_keeps_its_own_draft_while_another_has_focus() {
        let mut parked = Parked::new();
        let mut one = draft(1, "abc");
        one.selection = (1, 1);
        let mut two = draft(2, "");
        swap_drafts(&mut parked, Some(&one), Some(&mut two));
        assert!(two.buffer.is_empty(), "a field with no draft starts empty");
        two.buffer = "xy".into();
        two.selection = (2, 2);
        let mut back = draft(1, "");
        swap_drafts(&mut parked, Some(&two), Some(&mut back));
        assert_eq!((back.buffer.as_str(), back.selection), ("abc", (1, 1)));
        let mut again = draft(2, "");
        swap_drafts(&mut parked, Some(&back), Some(&mut again));
        assert_eq!((again.buffer.as_str(), again.selection), ("xy", (2, 2)));
        assert_eq!(parked.len(), 1, "the focused field's entry is consumed");
    }

    #[test]
    fn set_text_rewrites_the_focused_draft_and_parks_for_any_other() {
        let mut parked = Parked::new();
        let mut field = draft(1, "old");
        field.history.record(("o".into(), (0, 0)), None);
        field.goal_x = Some((12.0, 0));
        let id = field.id;
        assert!(store_draft(&mut parked, Some(&mut field), "calendar@eDP-1", id, "héllo"));
        assert_eq!((field.buffer.as_str(), field.selection, field.goal_x), ("héllo", (6, 6), None));
        assert!(field.history.undo.is_empty() && parked.is_empty());

        let other = layout::scene::NodeId::test(2);
        assert!(!store_draft(&mut parked, Some(&mut field), "calendar@eDP-1", other, "prefill"));
        assert_eq!(parked[&("calendar@eDP-1".to_string(), other)], ("prefill".to_string(), (7, 7)));
        assert!(!store_draft(&mut parked, None, "calendar@eDP-1", other, ""));
        assert!(parked.is_empty(), "an empty text clears a parked draft");
    }
}
