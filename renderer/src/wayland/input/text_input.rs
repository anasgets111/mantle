//! Plain field composition through text-input-v3. Secure fields never enable it.

use wayland_client::globals::GlobalList;
use wayland_client::{Dispatch, delegate_noop};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};

use super::*;
use crate::layout::field_rows;
use crate::text::shaping;
use crate::wayland::surface::TrackedRole;

type TextInputProxy = zwp_text_input_v3::ZwpTextInputV3;
type FieldId = (String, layout::scene::NodeId);
type LastState = (Option<(String, i32, i32)>, Option<(i32, i32, i32, i32)>);

#[derive(Default)]
struct Pending {
    preedit: Option<(String, i32, i32)>,
    commit: Option<String>,
    delete: (u32, u32),
}

pub(super) struct Preedit {
    pub text: String,
    pub cursor: (i32, i32),
}

#[derive(Default)]
pub(in crate::wayland) struct TextInput {
    manager: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    input: Option<TextInputProxy>,
    entered: Option<String>,
    enabled: Option<FieldId>,
    preedit: Option<Preedit>,
    pending: Pending,
    last: Option<LastState>,
    commits: u32,
    enabled_at: u32,
    other_changed: bool,
    serial_blocked: bool,
}

impl TextInput {
    pub(in crate::wayland) fn bind(globals: &GlobalList, qh: &QueueHandle<App>) -> Self {
        Self { manager: globals.bind(qh, 1..=1, ()).ok(), ..Self::default() }
    }

    pub(super) fn attach(&mut self, qh: &QueueHandle<App>, seat: &wl_seat::WlSeat) {
        if self.input.is_none() {
            self.input = self.manager.as_ref().map(|manager| manager.get_text_input(seat, qh, ()));
        }
    }

    pub(super) fn detach(&mut self) {
        if let Some(input) = self.input.take() {
            input.destroy();
        }
        *self = Self { manager: self.manager.take(), ..Self::default() };
    }

    fn commit(&mut self, input: &TextInputProxy) {
        input.commit();
        self.commits = self.commits.wrapping_add(1);
    }

    fn disable(&mut self, input: &TextInputProxy) -> Option<String> {
        if self.enabled.is_some() {
            input.disable();
            self.commit(input);
        }
        let old = self.enabled.take().map(|(surface, _)| surface);
        self.preedit = None;
        self.pending = Pending::default();
        self.last = None;
        self.other_changed = false;
        self.serial_blocked = false;
        self.enabled_at = 0;
        old
    }

    pub(super) fn composing(&self, surface: &str, id: layout::scene::NodeId) -> Option<&Preedit> {
        self.enabled.as_ref().filter(|(s, node)| s == surface && *node == id)?;
        self.preedit.as_ref()
    }

    pub(super) fn owns_text(&self) -> bool {
        // ponytail: v3 lacks IME activation; suppress raw text only during composition until activation is exposed.
        self.enabled.is_some()
            && (self.preedit.is_some() || self.pending.preedit.is_some() || self.pending.commit.is_some())
    }

    pub(super) fn note_other_change(&mut self) {
        self.other_changed = true;
        self.serial_blocked = false;
    }

    fn stage(&mut self, event: zwp_text_input_v3::Event) {
        use zwp_text_input_v3::Event;
        match event {
            Event::PreeditString { text, cursor_begin, cursor_end } => {
                self.pending.preedit = Some((text.unwrap_or_default(), cursor_begin, cursor_end));
            }
            Event::CommitString { text } => self.pending.commit = Some(text.unwrap_or_default()),
            Event::DeleteSurroundingText { before_length, after_length } => {
                self.pending.delete = (before_length, after_length);
            }
            _ => unreachable!("only staged text-input events reach here"),
        }
    }

    fn finish(&mut self, serial: u32, focused: Option<&FieldId>) -> Option<Pending> {
        let pending = std::mem::take(&mut self.pending);
        let enabled = self.enabled.as_ref()?;
        if serial < self.enabled_at || focused != Some(enabled) {
            return None;
        }
        self.preedit = pending.preedit.as_ref().and_then(|(text, begin, end)| {
            (!text.is_empty() && !text.chars().any(char::is_control))
                .then(|| Preedit { text: text.clone(), cursor: (*begin, *end) })
        });
        self.serial_blocked = serial != self.commits;
        Some(pending)
    }
}

fn surrounding(text: &str, selection: (usize, usize)) -> Option<(String, i32, i32)> {
    let (from, to) = (selection.0.min(selection.1), selection.0.max(selection.1));
    if to > text.len() || to - from > 4000 {
        return None;
    }
    let budget = 4000 - (to - from);
    let start = text.ceil_char_boundary(from.saturating_sub(budget / 2));
    let end = text.floor_char_boundary((start + 4000).min(text.len()));
    Some((text[start..end].to_string(), (selection.1 - start) as i32, (selection.0 - start) as i32))
}

fn advertised_surrounding(
    text: &str,
    selection: (usize, usize),
    preedit: Option<&Preedit>,
) -> Option<(String, i32, i32)> {
    if preedit.is_none() {
        return surrounding(text, selection);
    }
    let (from, to) = (selection.0.min(selection.1), selection.0.max(selection.1));
    let without_selection = [text.get(..from)?, text.get(to..)?].concat();
    surrounding(&without_selection, (from, from))
}

fn cursor_rect(
    root: &layout::ResolvedNode,
    id: layout::scene::NodeId,
    text: &str,
    (caret, upstream): (usize, bool),
    shaping: &ShapingHandle,
) -> Option<(i32, i32, i32, i32)> {
    let path = layout::hit::path_to_node(root, id)?;
    let node = *path.last()?;
    let rect = node.content_box(layout::hit::absolute_rect(&path)?);
    let node::PaintStyle::TextField { target: None, face, align, caret: bar, multiline, .. } = node.paint.as_ref()?
    else {
        return None;
    };
    // Where the caret's line starts and its top, on a multiline field's row under its scroll.
    let (x, top) = if multiline.is_some() {
        let width = field_rows::wrap_width(rect.width, bar.width);
        field_rows::with_rows(text, face, width, shaping, |rows| {
            let index = field_rows::row_of(rows, caret, upstream);
            let row = rows.get(index)?;
            let scroll = field_rows::clamp_scroll(node.scrolled, rows.len(), face.line_height, rect.height);
            Some((
                row.left(*align, rect.x, width) + row.caret_x(caret),
                rect.y - scroll + index as f32 * face.line_height,
            ))
        })?
    } else {
        let shaped = layout::hit::field_line(text, face, shaping);
        let line = shaped.as_ref().and_then(|shaped| shaped.shaped.first());
        let left =
            layout::field_rows::field_line_left(text, line, *align, rect.x, rect.x + rect.width, caret, bar.width, 1.0);
        let cx = line.map_or(0.0, |line| shaping::caret_x(text, line, caret));
        (left + cx, rect.y + ((rect.height - face.line_height) / 2.0).max(0.0))
    };
    let bar_height = bar.bar_height(face.line_height);
    let matrix = layout::hit::path_transform(&path);
    let bounds = node::transformed_bounds(
        matrix,
        LogicalRect { x, y: top + (face.line_height - bar_height) / 2.0, width: bar.width, height: bar_height },
    );
    Some((
        bounds.x.round() as i32,
        bounds.y.round() as i32,
        bounds.width.ceil().max(1.0) as i32,
        bounds.height.ceil().max(1.0) as i32,
    ))
}

impl App {
    pub(in crate::wayland::input) fn cancel_text_input_composition(&mut self) {
        if !self.text_input.owns_text()
            && self.text_input.pending.preedit.is_none()
            && self.text_input.pending.commit.is_none()
            && self.text_input.pending.delete == (0, 0)
        {
            return;
        }
        if let Some(input) = self.text_input.input.clone()
            && let Some(old) = self.text_input.disable(&input)
        {
            self.mark_field_input_changed(&old);
        }
    }

    pub(in crate::wayland::input) fn invalidate_text_input_focus(&mut self) {
        let still_focused = self.focus.text_field.as_ref().is_some_and(|field| {
            self.text_field_takes_keys(field)
                && self.text_input.enabled.as_ref() == Some(&(field.surface_id.clone(), field.id))
        });
        if !still_focused
            && let Some(input) = self.text_input.input.clone()
            && let Some(old) = self.text_input.disable(&input)
        {
            self.mark_field_input_changed(&old);
        }
    }

    /// What maps `surface_id`'s coordinates onto the surface text input entered: zero on that one, the
    /// summed popup positions on one shown under it. `None` on any other, before a popup's first
    /// configure, and on a popup while a secure field shows anywhere under the entered surface: `disable`
    /// is asynchronous, so a key typed right after moving there could still reach the input method.
    fn text_input_offset(&self, surface_id: &str) -> Option<(i32, i32)> {
        let entered = self.text_input.entered.as_deref()?;
        let field = self.surfaces.iter().position(|s| s.surface_id == surface_id)?;
        let on_popup = matches!(self.surfaces[field].role, TrackedRole::Popup { .. });
        let mut offset = (0, 0);
        for index in self.popup_ancestry(field) {
            let tracked = &self.surfaces[index];
            if tracked.surface_id == entered {
                return (!on_popup || !self.shows_secure_field_under(entered)).then_some(offset);
            }
            let TrackedRole::Popup { parent_id: Some(parent), position: Some((x, y)), .. } = &tracked.role else {
                return None;
            };
            let (left, top) = self.parent_origin(parent);
            offset = (offset.0 + x + left as i32, offset.1 + y + top as i32);
        }
        None
    }

    pub(in crate::wayland) fn sync_text_input(&mut self) {
        let Some(input) = self.text_input.input.clone() else { return };
        let field = self.focus.text_field.as_ref().filter(|field| self.text_field_takes_keys(field));
        let desired = field.and_then(|field| Some((field, self.text_input_offset(&field.surface_id)?)));
        let offset = desired.map_or((0, 0), |(_, offset)| offset);
        let desired_id = desired.map(|(field, _)| (field.surface_id.clone(), field.id));
        if desired_id != self.text_input.enabled {
            if let Some(old) = self.text_input.disable(&input) {
                self.mark_field_input_changed(&old);
            }
            if let Some(id) = desired_id.clone() {
                input.enable();
                input.set_content_type(zwp_text_input_v3::ContentHint::None, zwp_text_input_v3::ContentPurpose::Normal);
                self.text_input.enabled = Some(id);
                self.text_input.enabled_at = self.text_input.commits.wrapping_add(1);
            }
        }
        if self.text_input.serial_blocked {
            return;
        }
        let Some(field) = self.focus.text_field.as_ref().filter(|_| desired_id.is_some()) else { return };
        let (shown, caret) = if let Some(preedit) = self.text_input.composing(&field.surface_id, field.id) {
            let (shown, range, caret) =
                layout::paint::compose_preedit(&field.buffer, field.selection, &preedit.text, preedit.cursor);
            (shown, (caret.map_or(range.end, |(_, caret)| caret), false))
        } else {
            (field.buffer.clone(), (field.selection.1, field.upstream))
        };
        let rect = self
            .client
            .scene()
            .surface(&field.surface_id)
            .and_then(|root| cursor_rect(root, field.id, &shown, caret, &self.shaping))
            .map(|(x, y, width, height)| (x + offset.0, y + offset.1, width, height));
        let surrounding = advertised_surrounding(
            &field.buffer,
            field.selection,
            self.text_input.composing(&field.surface_id, field.id),
        );
        let next = (surrounding, rect);
        if self.text_input.last.as_ref() == Some(&next) && !self.text_input.other_changed {
            return;
        }
        if self.text_input.other_changed {
            input.set_text_change_cause(zwp_text_input_v3::ChangeCause::Other);
        }
        if let Some((text, cursor, anchor)) = &next.0 {
            input.set_surrounding_text(text.clone(), *cursor, *anchor);
        }
        if let Some((x, y, width, height)) = next.1 {
            input.set_cursor_rectangle(x, y, width, height);
        }
        self.text_input.commit(&input);
        self.text_input.last = Some(next);
        self.text_input.other_changed = false;
    }
}

impl Dispatch<TextInputProxy, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &TextInputProxy,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.text_input.input.as_ref() != Some(proxy) {
            return;
        }
        use zwp_text_input_v3::Event;
        match event {
            Event::Enter { surface } => {
                state.text_input.entered = state.surface_id_for(&surface).map(str::to_owned);
                state.sync_text_input();
            }
            Event::Leave { .. } => {
                state.text_input.entered = None;
                if let Some(old) = state.text_input.disable(proxy) {
                    state.mark_field_input_changed(&old);
                }
            }
            event
            @ (Event::PreeditString { .. } | Event::CommitString { .. } | Event::DeleteSurroundingText { .. }) => {
                state.text_input.stage(event);
            }
            Event::Done { serial } => {
                let had_preedit = state.text_input.preedit.is_some();
                let focused = state
                    .focus
                    .text_field
                    .as_ref()
                    .filter(|field| state.text_field_takes_keys(field))
                    .map(|field| (field.surface_id.clone(), field.id));
                let Some(pending) = state.text_input.finish(serial, focused.as_ref()) else { return };
                let Some((old, _)) = focused else { return };
                let visible_change = had_preedit || pending.preedit.is_some();
                state.apply_ime_edit(pending.delete, pending.commit.as_deref());
                if visible_change {
                    state.mark_field_input_changed(&old);
                }
                state.sync_text_input();
            }
            _ => {}
        }
    }
}

delegate_noop!(App: zwp_text_input_manager_v3::ZwpTextInputManagerV3);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::main_loop;
    use crate::wayland::surface::MapState;
    use crate::wayland::test_support::Wire;

    fn field(n: u64) -> FieldId {
        ("panel@TEST".into(), layout::scene::NodeId::test(n))
    }

    fn preedit(text: &str) -> zwp_text_input_v3::Event {
        zwp_text_input_v3::Event::PreeditString { text: Some(text.into()), cursor_begin: 3, cursor_end: 3 }
    }

    #[test]
    fn surrounding_text_keeps_selection_and_utf8_boundaries_within_the_protocol_limit() {
        let text = format!("{}é{}", "a".repeat(3000), "b".repeat(3000));
        let (window, cursor, anchor) = surrounding(&text, (3000, 3002)).unwrap();
        assert!(window.len() <= 4000);
        assert_eq!(&window[anchor as usize..cursor as usize], "é");
        assert_eq!(surrounding(&text, (0, 5000)), None);
        assert_eq!(surrounding("aéz", (3, 1)), Some(("aéz".to_string(), 1, 3)));
    }

    #[test]
    fn done_batches_preedit_commit_and_delete_for_its_enabled_field() {
        let id = field(1);
        let mut input = TextInput { enabled: Some(id.clone()), commits: 4, enabled_at: 4, ..TextInput::default() };
        input.stage(preedit("語"));
        input.stage(zwp_text_input_v3::Event::CommitString { text: Some("字".into()) });
        input.stage(zwp_text_input_v3::Event::DeleteSurroundingText { before_length: 1, after_length: 2 });
        assert!(input.owns_text());
        let pending = input.finish(4, Some(&id)).unwrap();
        assert_eq!(pending.commit.as_deref(), Some("字"));
        assert_eq!(pending.delete, (1, 2));
        assert_eq!(input.preedit.as_ref().map(|preedit| preedit.text.as_str()), Some("語"));
        assert!(!input.serial_blocked);
    }

    #[test]
    fn empty_done_clears_preedit_and_a_commit_does_not_latch_raw_key_ownership() {
        let id = field(1);
        let mut input = TextInput { enabled: Some(id.clone()), commits: 1, enabled_at: 1, ..TextInput::default() };
        input.stage(preedit("文"));
        let preedit_only = input.finish(1, Some(&id)).unwrap();
        assert!(preedit_only.commit.is_none() && preedit_only.delete == (0, 0));
        assert_eq!(input.preedit.as_ref().map(|preedit| preedit.text.as_str()), Some("文"));
        let empty = input.finish(1, Some(&id)).unwrap();
        assert!(empty.preedit.is_none() && empty.commit.is_none() && empty.delete == (0, 0));
        assert!(input.preedit.is_none(), "done resets pending preedit to its empty initial state");
        input.stage(preedit("文"));
        input.finish(1, Some(&id)).unwrap();
        assert_eq!(input.preedit.as_ref().map(|preedit| preedit.text.as_str()), Some("文"));
        input.stage(zwp_text_input_v3::Event::CommitString { text: Some("字".into()) });
        input.finish(1, Some(&id)).unwrap();
        assert!(input.preedit.is_none());
        assert!(!input.owns_text(), "plain keys resume after the IME commits");
    }

    /// The IME rectangle is the caret bar the field draws, in its own typeface and `caret` size, at a non-empty draft's caret.
    #[test]
    fn cursor_rectangle_is_the_caret_bar_of_the_fields_typeface() {
        let id = layout::scene::NodeId::test(1);
        let lua = mlua::Lua::new();
        let table = |src: &str| mlua::Value::Table(lua.load(src).eval().unwrap());
        let mut field = super::keyboard::tests::textfield(&lua, None);
        for (key, value) in [
            ("font_size", mlua::Value::Number(20.0)),
            ("line_height", mlua::Value::Number(2.0)),
            ("caret", table("return { width = 3, height = 0.5 }")),
        ] {
            field = super::keyboard::tests::with_property(field, key, value);
        }
        field.id = id;
        field.rect = LogicalRect { x: 10.0, y: 10.0, width: 100.0, height: 60.0 };
        let root = layout::ResolvedNode::test("panel", (0.0, 0.0, 200.0, 100.0), vec![field]);
        let shaping = ShapingHandle::spawn();
        let node::PaintStyle::TextField { face, .. } = root.children[0].paint.as_ref().unwrap() else { unreachable!() };
        let line = layout::hit::field_line("ab", face, &shaping).unwrap();
        let cx = shaping::caret_x("ab", &line.shaped[0], 2);
        // A 40px line in a 60px box starts 10 down, and the 20px bar centres in it: 10 + 10 + 10.
        assert_eq!(cursor_rect(&root, id, "ab", (2, false), &shaping), Some(((10.0 + cx).round() as i32, 30, 3, 20)));
    }

    /// A window with a `geometry_inset`, its popup `outer` and that one's popup `inner`, each with a plain
    /// field; `place` also has two secure ones, shown by `secret`. The window has the keyboard and text input.
    fn nested_popups(place: &str) -> (Wire, u32) {
        let mut wire = Wire::new(&format!(
            r#"secret, busy = state("secret", false), state("busy", false)
            local function pass(name) return textfield {{ visible = secret, disabled = busy, width = 80, height = 20,
                secure_submit = {{ capability = "secrets", action = "store", name = name }} }} end
            local function fields(id)
                local list = {{ textfield {{ width = 80, height = 20, on_change = function() end }} }}
                if id == "{place}" then list[2], list[3] = pass("a"), pass("b") end
                return column {{ children = list }}
            end
            local function under(id, parent) return popup {{ id = id, parent = parent, visible = true, grab = false,
                anchor_rect = {{ x = 0, y = 0, width = 10, height = 10 }}, width = 90, height = 70, child = fields(id) }} end
            return {{ window {{ id = "win", geometry_inset = {{ left = 7, top = 9 }}, child = fields("win") }},
                under("outer", "win"), under("inner", "outer") }}"#
        ));
        wire.mock.send_seat_capabilities(&wire.app, 2);
        wire.roundtrip();
        for (id, at) in [("outer", [10, 20, 90, 70]), ("inner", [-3, 4, 90, 70])] {
            configure_popup(&mut wire, id, at);
        }
        let input = wire.app.text_input.input.as_ref().expect("a keyboard brings a text input").id().protocol_id();
        let window = wire.app.surfaces[0].role.wl_surface().unwrap().id().protocol_id();
        wire.app.focus.keyboard = Some("win".into());
        wire.mock.send(input, 0, &window.to_ne_bytes()); // zwp_text_input_v3.enter
        wire.roundtrip();
        (wire, input)
    }

    fn configure_popup(wire: &mut Wire, id: &str, at: [i32; 4]) {
        let tracked = wire.app.surfaces.iter_mut().find(|s| s.surface_id == id).unwrap();
        tracked.map_state = MapState::Unmapped; // No GL here to paint a mapped one with.
        let TrackedRole::Popup { popup: Some(popup), .. } = &tracked.role else { panic!("{id} is shown") };
        let (xdg, surface) = (popup.xdg_popup().id().protocol_id(), popup.xdg_surface().id().protocol_id());
        wire.mock.send(xdg, 0, &at.map(i32::to_ne_bytes).concat());
        wire.mock.send(surface, 0, &1u32.to_ne_bytes());
        wire.roundtrip();
    }

    /// Tab until the plain field on `surface_id` has the focus, then the turn's text-input upkeep.
    fn tab_to(wire: &mut Wire, surface_id: &str) {
        for _ in 0..5 {
            wire.app.apply_key(&super::keyboard::tests::key(Keysym::Tab, None), false, None);
            main_loop::settle_focus_after_turn(&mut wire.app);
            wire.roundtrip();
            let secure = wire.app.focus.secure.is_some();
            assert!(!secure || wire.app.text_input.enabled.is_none(), "an input method would read the secure draft");
            if !secure && wire.app.focus.text_field.as_ref().is_some_and(|field| field.surface_id == surface_id) {
                return;
            }
        }
        panic!("Tab never reached {surface_id}");
    }

    /// Whether the last `enable` or `disable` on the wire was an `enable`.
    fn enabled(wire: &Wire, input: u32) -> bool {
        let log = wire.mock.requests.lock().unwrap();
        log.iter().rev().find(|&&(id, op, _)| id == input && matches!(op, 1 | 2)).is_some_and(|&(_, op, _)| op == 1)
    }

    /// #15. Text input enters the window that has the keyboard, never its popups, so a popup's field composes
    /// through the window, its cursor rectangle in the window's coordinates and moving with the popup.
    #[test]
    fn a_popup_field_composes_through_the_surface_text_input_entered() {
        let (mut wire, input) = nested_popups("none");
        tab_to(&mut wire, "win");
        let own = wire.mock.last_cursor_rect(input).unwrap();
        let from_own = |dx, dy| Some([own[0] + dx, own[1] + dy, own[2], own[3]]);
        tab_to(&mut wire, "outer");
        assert!(enabled(&wire, input), "the field in the popup takes the input method");
        assert_eq!(wire.mock.last_cursor_rect(input), from_own(7 + 10, 9 + 20));
        tab_to(&mut wire, "inner");
        assert!(enabled(&wire, input));
        assert_eq!(wire.mock.last_cursor_rect(input), from_own(7 + 10 - 3, 9 + 20 + 4));
        configure_popup(&mut wire, "outer", [30, 40, 90, 70]);
        main_loop::settle_focus_after_turn(&mut wire.app);
        wire.roundtrip();
        assert_eq!(wire.mock.last_cursor_rect(input), from_own(7 + 30 - 3, 9 + 40 + 4), "it follows a moved parent");
    }

    /// ADR-0236. A secure field shown anywhere under the entered surface keeps the input method off the
    /// popups' plain fields too, and Tab onto it never enables one (asserted in `tab_to`).
    #[test]
    fn a_shown_secure_field_keeps_the_input_method_off_every_popup_field() {
        for place in ["win", "outer", "inner"] {
            let (mut wire, input) = nested_popups(place);
            tab_to(&mut wire, "outer");
            assert!(enabled(&wire, input), "{place}: hidden secure fields keep nothing off");
            for shown in [true, false] {
                wire.app.client.lua().load(format!("secret:set({shown})")).exec().unwrap();
                assert!(wire.app.client.re_resolve_if_dirty());
                main_loop::settle_focus_after_resolve(&mut wire.app);
                main_loop::settle_focus_after_turn(&mut wire.app);
                wire.roundtrip();
                assert_eq!(enabled(&wire, input), !shown, "{place}: shown {shown}");
                for popup in ["inner", "outer"] {
                    tab_to(&mut wire, popup);
                    assert_eq!(enabled(&wire, input), !shown, "{place}: Tab to {popup}, shown {shown}");
                }
            }
            // A prompt disabled while its answer is checked still counts.
            wire.app.client.lua().load("secret:set(true) busy:set(true)").exec().unwrap();
            assert!(wire.app.client.re_resolve_if_dirty());
            main_loop::settle_focus_after_resolve(&mut wire.app);
            for popup in ["inner", "outer"] {
                tab_to(&mut wire, popup);
                assert!(!enabled(&wire, input), "{place}: Tab to {popup} beside a disabled secure field");
            }
        }
    }

    /// niri enters text input on a grabbing popup itself. A secure field beside the plain one still turns it off.
    #[test]
    fn a_popup_text_input_entered_directly_composes_only_without_a_secure_field() {
        let (mut wire, input) = nested_popups("outer");
        let id = |wire: &Wire, at: usize| wire.app.surfaces[at].role.wl_surface().unwrap().id().protocol_id();
        let outer = wire.app.surfaces.iter().position(|s| s.surface_id == "outer").unwrap();
        let (window, popup) = (id(&wire, 0), id(&wire, outer));
        wire.app.focus.keyboard = Some("outer".into());
        wire.mock.send(input, 1, &window.to_ne_bytes()); // zwp_text_input_v3.leave
        wire.mock.send(input, 0, &popup.to_ne_bytes());
        wire.roundtrip();
        tab_to(&mut wire, "outer");
        assert!(enabled(&wire, input), "nothing secure shows");
        wire.app.client.lua().load("secret:set(true)").exec().unwrap();
        assert!(wire.app.client.re_resolve_if_dirty());
        main_loop::settle_focus_after_resolve(&mut wire.app);
        tab_to(&mut wire, "outer");
        assert!(!enabled(&wire, input), "a secure field shows in the popup");
    }
}
