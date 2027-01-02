//! `mantle input`: synthetic pointer and keyboard events for one named surface, fed to the handlers
//! real `wl_pointer` and `wl_keyboard` events reach. Never touches another client, the real focus,
//! the cursor, a lock surface or a `secure_submit` field.

use shared::{InputButton, InputStep};
use xkbcommon::xkb;

use super::*;
use crate::layout::instance::is_instance_of;
use crate::wayland::surface::TrackedRole;

/// Index into `names` of the instance `wanted` names: an exact id first, then the one instance of a
/// declared id (`bar` for `bar@eDP-1`). Several instances need `id@output`.
fn resolve(names: &[&str], wanted: &str) -> Result<usize, String> {
    if let Some(exact) = names.iter().position(|name| *name == wanted) {
        return Ok(exact);
    }
    let of_it: Vec<usize> = (0..names.len()).filter(|&i| is_instance_of(names[i], wanted)).collect();
    match of_it.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!("no shown surface {wanted:?}; shown: {}", names.join(", "))),
        many => {
            let named: Vec<&str> = many.iter().map(|&i| names[i]).collect();
            Err(format!("{wanted:?} has {} instances; name one of: {}", many.len(), named.join(", ")))
        }
    }
}

/// A key combo as the event the keyboard path takes, and the (ctrl, shift) it holds down. Only those
/// two modifiers change what a plain field does.
fn parse_combo(combo: &str) -> Result<(KeyEvent, (bool, bool)), String> {
    let (held, name) = if combo == "+" {
        ("", "plus")
    } else if let Some(held) = combo.strip_suffix("++") {
        (held, "plus")
    } else {
        combo.rsplit_once('+').unwrap_or(("", combo))
    };
    let (mut ctrl, mut shift) = (false, false);
    for modifier in held.split('+').filter(|word| !word.is_empty()) {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            other => return Err(format!("{combo:?}: modifier {other:?} is not ctrl or shift")),
        }
    }
    let mut chars = name.chars();
    let keysym = match (chars.next(), chars.next()) {
        // `shift+a` is the keysym `A`, as a layout would send it.
        (Some(c), None) if shift && c.is_ascii_lowercase() => Keysym::from_char(c.to_ascii_uppercase()),
        (Some(c), None) => Keysym::from_char(c),
        _ => {
            let exact = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
            if exact.raw() == 0 { xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE) } else { exact }
        }
    };
    let keysym = if shift && keysym == Keysym::Tab { Keysym::ISO_Left_Tab } else { keysym };
    if keysym.raw() == 0 {
        return Err(format!("{combo:?}: no key named {name:?}"));
    }
    let text = xkb::keysym_to_utf8(keysym);
    let utf8 = (!ctrl && !text.is_empty()).then_some(text);
    Ok((KeyEvent { time: 0, raw_code: 0, keysym, utf8 }, (ctrl, shift)))
}

/// Every key step parses, checked before the first step runs so a bad combo delivers nothing.
fn check_combos(steps: &[InputStep]) -> Result<(), String> {
    steps.iter().try_for_each(|step| match step {
        InputStep::Key(combo) => parse_combo(combo).map(drop),
        _ => Ok(()),
    })
}

/// Every shown `textfield` under `node`.
fn shown_fields<'a>(node: &'a crate::layout::ResolvedNode, out: &mut Vec<&'a crate::layout::ResolvedNode>) {
    if node.visible && !node.leaving {
        out.extend((node.kind == "textfield").then_some(node));
        node.content_children().for_each(|child| shown_fields(child, out));
    }
}

fn evdev(button: InputButton) -> u32 {
    match button {
        InputButton::Left => BTN_LEFT,
        InputButton::Right => BTN_RIGHT,
        InputButton::Middle => BTN_MIDDLE,
    }
}

impl App {
    /// Runs every step of `inject` on its surface, stopping at the first refusal; earlier steps have
    /// run. The tree is not re-resolved between steps, as between events of one real frame.
    pub(in crate::wayland) fn inject_input(&mut self, inject: &shared::Inject) -> Result<(), String> {
        let shown: Vec<usize> =
            (0..self.surfaces.len()).filter(|&i| self.surfaces[i].role.wl_surface().is_some()).collect();
        let names: Vec<&str> = shown.iter().map(|&i| self.surfaces[i].surface_id.as_str()).collect();
        let index = shown[resolve(&names, &inject.surface)?];
        let surface_id = self.surfaces[index].surface_id.clone();
        if matches!(self.surfaces[index].role, TrackedRole::Lock { .. }) {
            return Err(format!("{surface_id} is a lock surface"));
        }
        check_combos(&inject.steps)?;
        for step in &inject.steps {
            match step {
                InputStep::Move { x, y } => self.inject_motion(index, (*x, *y)),
                InputStep::Press(button) => self.inject_button(index, *button, true)?,
                InputStep::Release(button) => self.inject_button(index, *button, false)?,
                InputStep::Wheel { x, y, dy } => {
                    self.inject_motion(index, (*x, *y));
                    let value120 = (dy * 120.0).round() as i32;
                    let vertical = smithay_client_toolkit::seat::pointer::AxisScroll { value120, ..Default::default() };
                    self.scroll_at(index, (*x, *y), &Default::default(), &vertical, None);
                }
                InputStep::Leave => self.pointer_left_destroyed_surface(index),
                InputStep::Key(combo) => {
                    let (event, modifiers) = parse_combo(combo)?;
                    self.inject_key(&surface_id, &event, modifiers)?;
                }
                InputStep::Text(text) => self.inject_text(&surface_id, text)?,
            }
        }
        Ok(())
    }

    fn inject_motion(&mut self, index: usize, position: (f64, f64)) {
        let here = self.pointer_at.as_ref().is_some_and(|(id, _)| *id == self.surfaces[index].surface_id);
        if !here
            && let Some(previous) = self
                .pointer_at
                .as_ref()
                .and_then(|(id, _)| self.surfaces.iter().position(|surface| &surface.surface_id == id))
        {
            self.pointer_left_destroyed_surface(previous);
        }
        let kind = if here { PointerEventKind::Motion { time: 0 } } else { PointerEventKind::Enter { serial: 0 } };
        self.pointer_event(index, position, &kind, true);
        self.sync_pointer(index);
    }

    fn inject_button(&mut self, index: usize, button: InputButton, pressed: bool) -> Result<(), String> {
        let surface_id = &self.surfaces[index].surface_id;
        let position = match &self.pointer_at {
            Some((id, position)) if id == surface_id => *position,
            _ => return Err(format!("the pointer is not on {surface_id}; `move` it there first")),
        };
        if self.reaches_a_secret(index, position) {
            return Err(format!("{surface_id} has a `secure_submit` field or submit button there"));
        }
        let (button, serial) = (evdev(button), 0);
        let kind = if pressed {
            PointerEventKind::Press { time: 0, button, serial }
        } else {
            PointerEventKind::Release { time: 0, button, serial }
        };
        let surface_id = surface_id.clone();
        self.keeping_foreign_focus(&surface_id, |app| app.mouse_event(index, position, &kind, true));
        Ok(())
    }

    /// Runs `deliver` as though `surface_id` held the keyboard and `ctrl`/`shift` were the only
    /// modifiers down, then puts the real keyboard focus and modifiers back. Refuses while a masked
    /// field holds focus: injection never reaches a secret.
    fn with_injected_keyboard<T>(
        &mut self,
        surface_id: &str,
        (ctrl, shift): (bool, bool),
        deliver: impl FnOnce(&mut Self) -> T,
    ) -> Result<T, String> {
        if self.focus.secure.is_some() {
            return Err("a `secure_submit` field holds the keyboard".to_string());
        }
        // A hold left from a check that is over silences nothing here; the next `enter` still needs it.
        let over = if self.held_secure_is_checked() { None } else { self.focus.held_secure.take() };
        let focus = self.focus.keyboard.replace(surface_id.to_string());
        let held = std::mem::replace(&mut self.held, Held { ctrl, shift, ..Held::default() });
        let result = self.keeping_foreign_focus(surface_id, deliver);
        self.focus.keyboard = focus;
        if over.is_some() {
            self.focus.held_secure = over;
        }
        // The scope moved back, and `focus_visible` follows it.
        self.sync_focused();
        self.held = held;
        Ok(result)
    }

    /// `mantle input key`: [`Self::apply_key`] with no serial and no repeat, so the clipboard chords
    /// that need the compositor's selection are refused, then the key's `on_key_release`.
    fn inject_key(&mut self, surface_id: &str, event: &KeyEvent, modifiers: (bool, bool)) -> Result<(), String> {
        if modifiers.0 && matches!(event.keysym, Keysym::c | Keysym::C | Keysym::x | Keysym::X | Keysym::v | Keysym::V)
        {
            return Err("copy, cut and paste need the compositor's clipboard".to_string());
        }
        self.with_injected_keyboard(surface_id, modifiers, |app| {
            keyboard::take_press(&mut app.pressed_keys, event.raw_code);
            app.apply_key(event, false, None);
            app.release_offered_key(event.raw_code);
        })
    }

    /// `mantle input type`: the commit path of an input method, so `max_length` and `on_change`
    /// apply. Fails when no plain field is typing, which a real keystroke would drop silently.
    fn inject_text(&mut self, surface_id: &str, text: &str) -> Result<(), String> {
        check_injected_text(text)?;
        self.with_injected_keyboard(surface_id, (false, false), |app| {
            app.prune_text_field_focus();
            if !app.focus.text_field.as_ref().is_some_and(|field| app.text_field_takes_keys(field)) {
                let mut fields = Vec::new();
                app.client.scene().surface(surface_id).into_iter().for_each(|tree| shown_fields(tree, &mut fields));
                // `focused_field` refuses only a disabled field or one without a handler.
                if !fields.iter().any(|f| keyboard::focused_field(&[f]).is_some())
                    && fields.iter().any(|f| !f.is_disabled_field())
                {
                    return Err(format!(
                        "{surface_id}'s textfield has neither `on_change` nor `on_submit`, so it takes no focus"
                    ));
                }
                return Err(format!("no textfield is focused in {surface_id}; press one first"));
            }
            app.apply_ime_edit((0, 0), Some(text));
            Ok(())
        })?
    }
}

/// The text `ime_change` would drop silently, named so `mantle input type` can fail.
fn check_injected_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err("`type` needs text".to_string());
    }
    if text.chars().any(char::is_control) {
        return Err("text with a control character is dropped; send those through `key`".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::test_support::MockWayland;
    use smithay_client_toolkit::shell::xdg::popup::PopupHandler;
    use wayland_client::EventQueue;

    #[test]
    fn a_name_picks_its_instance_and_several_need_the_output() {
        let names = ["bar@A", "bar@B", "menu", "bars@A"];
        assert_eq!(resolve(&names, "bar@B"), Ok(1));
        assert_eq!(resolve(&names, "menu"), Ok(2));
        assert_eq!(resolve(&names, "bars"), Ok(3), "one instance needs no output");
        let ambiguous = resolve(&names, "bar").unwrap_err();
        assert!(ambiguous.contains("bar@A") && ambiguous.contains("bar@B"), "{ambiguous}");
        let unknown = resolve(&names, "ba").unwrap_err();
        assert!(unknown.contains("no shown surface"), "{unknown}");
    }

    #[test]
    fn a_combo_names_its_key_and_holds_only_ctrl_and_shift() {
        let (event, held) = parse_combo("ctrl+a").unwrap();
        assert_eq!((event.keysym, event.utf8, held), (Keysym::a, None, (true, false)));
        let (event, held) = parse_combo("shift+a").unwrap();
        assert_eq!((event.keysym, event.utf8.as_deref(), held), (Keysym::A, Some("A"), (false, true)));
        let (event, held) = parse_combo("shift+Tab").unwrap();
        assert_eq!((event.keysym, held), (Keysym::ISO_Left_Tab, (false, true)), "what a layout sends for it");
        assert_eq!(parse_combo("Return").unwrap().0.keysym, Keysym::Return);
        assert_eq!(parse_combo("down").unwrap().0.keysym, Keysym::Down, "names are not case sensitive");
        assert_eq!(parse_combo("é").unwrap().0.utf8.as_deref(), Some("é"));
        assert_eq!(parse_combo("+").unwrap().0.keysym, Keysym::plus);
        let (event, held) = parse_combo("ctrl++").unwrap();
        assert_eq!((event.keysym, held), (Keysym::plus, (true, false)));
        for bad in ["alt+a", "ctrl+Nope", "ctrl+"] {
            assert!(parse_combo(bad).is_err(), "{bad}");
        }
    }

    /// A launcher (`keyboard_interactivity = mode`) with fields `a` (shown with `open`) and `b`.
    fn launcher(mode: &str) -> (App, tempfile::TempDir) {
        let (app, dir, _queue, _mock) = App::test_app_with_wire(&format!(
            r#"open, log, w = state("open", false), {{}}, state("w", 200)
            local function field(name) return textfield {{ width = 100, height = 20, autofocus = true, focused = focused(name),
                on_change = function(t) log[#log + 1] = name .. ":" .. t end }} end
            return panel {{ id = "launcher", layer = "top", output = "TEST", width = w, height = 80,
                keyboard_interactivity = {mode},
                child = column {{ children = {{ column {{ visible = open, children = {{ field("a") }} }}, field("b") }} }} }}"#
        ));
        (app, dir)
    }

    /// The compositor's `wl_keyboard.enter` on `surface_id`, after announcing a keyboard once.
    fn enter(app: &mut App, queue: &mut EventQueue<App>, mock: &MockWayland, surface_id: &str) {
        if app.keyboard.is_none() {
            mock.send_seat_capabilities(app, 2);
            queue.roundtrip(app).unwrap();
        }
        let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
        let tracked = app.surfaces.iter().find(|s| s.surface_id == surface_id);
        let surface = tracked.and_then(|s| s.role.wl_surface()).unwrap().clone();
        KeyboardHandler::enter(app, &conn, &qh, &keyboard, &surface, 0, &[], &[]);
    }

    fn leave(app: &mut App, queue: &EventQueue<App>, surface_id: &str) {
        let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
        let tracked = app.surfaces.iter().find(|s| s.surface_id == surface_id);
        let surface = tracked.and_then(|s| s.role.wl_surface()).unwrap().clone();
        KeyboardHandler::leave(app, &conn, &qh, &keyboard, &surface, 0);
    }

    /// One main-loop turn's focus upkeep and protocol state after `code`.
    fn turn(app: &mut App, code: &str) {
        app.run_lua(code);
        crate::wayland::main_loop::settle_focus_after_resolve(app);
        app.apply_resolved_surface_state();
        crate::wayland::main_loop::settle_focus_after_turn(app);
    }

    fn is_focused(app: &App, name: &str) -> bool {
        app.client.lua().load(format!("return focused({name:?}):get()")).eval().unwrap()
    }

    #[test]
    fn a_bound_keyboard_interactivity_turning_on_arms_autofocus_without_an_enter() {
        let (mut app, _dir) = launcher(r#"open:map(function(o) return o and "on_demand" or "none" end)"#);
        turn(&mut app, "open:set(true)");
        turn(&mut app, "w:set(300)");
        assert!(is_focused(&app, "a"), "#130: a later re-resolve keeps the armed field until `enter`");
        assert_eq!(app.inject_text("launcher@TEST", "ze"), Ok(()));
        assert_eq!(app.lua_log(), ["a:", "a:ze"]);
        turn(&mut app, "open:set(false)");
        turn(&mut app, "open:set(true)");
        assert_eq!(app.lua_log(), ["a:", "a:ze"], "closing arms nothing, not even `b`; reopening keeps the draft");
    }

    /// A key's text and modifiers as xkb gives them, with Alt, Super or AltGr held.
    #[test]
    fn alt_and_super_type_nothing_while_altgr_still_types() {
        const KEYMAP: &str = r#"xkb_keymap {
            xkb_keycodes { <Q> = 24; <ALT> = 64; <ALTGR> = 108; <SUPER> = 133; };
            xkb_types { virtual_modifiers LevelThree;
                type "ONE_LEVEL" { modifiers = none; };
                type "ALTGR" { modifiers = LevelThree; map[LevelThree] = Level2; }; };
            xkb_compatibility { virtual_modifiers LevelThree;
                interpret ISO_Level3_Shift { virtualModifier = LevelThree; action = SetMods(modifiers = LevelThree); };
                interpret Any + AnyOf(all) { action = SetMods(modifiers = modMapMods); }; };
            xkb_symbols { key <Q> { type = "ALTGR", [q, at] }; key <ALT> { [Alt_L] }; key <SUPER> { [Super_L] };
                key <ALTGR> { [ISO_Level3_Shift] };
                modifier_map Mod1 { <ALT> }; modifier_map Mod4 { <SUPER> }; modifier_map Mod5 { <ALTGR> }; };
        };"#;
        let keymap = xkb::Keymap::new_from_string(&xkb::Context::new(0), KEYMAP.into(), 1, 0).unwrap();
        for (field, secure) in [
            ("on_change = function(t) log[#log + 1] = t end", false),
            (r#"secure_submit = { capability = "lock", action = "authenticate" }"#, true),
        ] {
            let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(&field_with_on_key(field));
            enter(&mut app, &mut queue, &mock, "bar@TEST");
            for held in [64u32, 133, 108] {
                let mut state = xkb::State::new(&keymap);
                state.update_key(held.into(), xkb::KeyDirection::Down);
                let on = |name| state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE);
                app.held = Held { alt: on(xkb::MOD_NAME_ALT), logo: on(xkb::MOD_NAME_LOGO), ..Held::default() };
                let utf8 = state.key_get_utf8(24u32.into());
                let event =
                    KeyEvent { time: 0, raw_code: 16, keysym: state.key_get_one_sym(24u32.into()), utf8: Some(utf8) };
                press(&mut app, &queue, event);
            }
            if secure {
                let drawn = app.field_focus_for("bar@TEST");
                assert!(matches!(drawn, Some(layout::paint::FieldFocus::Masked { filled: 1, .. })), "only `@`");
                assert_eq!(app.lua_log(), [""; 0], "a secure field's keys never reach Lua");
            } else {
                assert_eq!(app.lua_log(), ["", "q:nil", "q:nil", "@"]);
            }
        }
    }

    /// The compositor's `wl_keyboard.key`, pressed.
    fn press(app: &mut App, queue: &EventQueue<App>, event: KeyEvent) {
        let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
        KeyboardHandler::press_key(app, &conn, &qh, &keyboard, 0, event);
    }

    /// The repeat a compositor sends itself, without text as SCTK hands it over.
    fn compositor_repeats(app: &mut App, queue: &EventQueue<App>, event: KeyEvent) {
        let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
        KeyboardHandler::repeat_key(app, &conn, &qh, &keyboard, 0, KeyEvent { utf8: None, ..event });
    }

    /// Pressing a bar that takes no keyboard makes niri take it from an on-demand panel, so the
    /// panel's `wl_keyboard.leave` lands between the press and its release.
    #[test]
    fn a_keyboard_leave_during_a_press_keeps_the_click() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"log = {}
            return {
                panel { id = "bar", layer = "top", width = 200, height = 40, anchor = { top = true, left = true },
                    child = rect { width = 200, height = 40, on_click = function() log[#log + 1] = "click" end } },
                panel { id = "drawer", layer = "top", width = 200, height = 40, anchor = { bottom = true, left = true },
                    keyboard_interactivity = "on_demand", child = rect { width = 200, height = 40 } },
            }"#,
        );
        for index in 0..2 {
            app.set_surface_size(index, (200, 40));
            app.map_on_configure(index);
        }
        let bar = app.surfaces.iter().position(|surface| surface.surface_id == "bar@TEST").unwrap();
        for leaves in [false, true] {
            enter(&mut app, &mut queue, &mock, "drawer@TEST");
            let at = |app: &mut App, kind| app.pointer_event(bar, (50.0, 20.0), &kind, false);
            at(&mut app, PointerEventKind::Press { time: 0, button: 0x110, serial: 7 });
            if leaves {
                leave(&mut app, &queue, "drawer@TEST");
            }
            at(&mut app, PointerEventKind::Release { time: 9, button: 0x110, serial: 9 });
        }
        assert_eq!(app.lua_log(), ["click", "click"]);
    }

    /// `1` keeps its text under every modifier, unlike a letter under Ctrl.
    #[test]
    fn a_held_key_repeats_as_it_was_pressed_whatever_modifier_changes() {
        let [none, ctrl, alt, logo] =
            [(false, false, false), (true, false, false), (false, true, false), (false, false, true)]
                .map(|(ctrl, alt, logo)| Held { ctrl, alt, logo, ..Held::default() });
        let plain = "on_change = function(t) log[#log + 1] = t end";
        let password = r#"secure_submit = { capability = "lock", action = "authenticate" }"#;
        for (field, secure, by_compositor) in
            [(plain, false, false), (plain, false, true), (password, true, false), (password, true, true)]
        {
            let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(&field_with_on_key(field));
            enter(&mut app, &mut queue, &mock, "bar@TEST");
            app.repeat_info = (!by_compositor).then(Default::default);
            for (pressed, then) in [(ctrl, none), (alt, none), (logo, none), (none, logo)] {
                app.held = pressed;
                press(&mut app, &queue, parse_combo("1").unwrap().0);
                app.held = then;
                if by_compositor {
                    compositor_repeats(&mut app, &queue, parse_combo("1").unwrap().0);
                }
                app.fire_due_repeat();
            }
            if secure {
                let drawn = app.field_focus_for("bar@TEST");
                assert!(
                    matches!(drawn, Some(layout::paint::FieldFocus::Masked { filled: 2, .. })),
                    "only the typed `1`"
                );
            } else {
                assert_eq!(app.lua_log(), ["", "1:nil", "1:nil", "1:nil", "1:nil", "1:nil", "1:nil", "1", "11"]);
            }
        }
    }

    /// A key held as the keyboard moves here goes on repeating in the compositor, and may be a password's.
    #[test]
    fn a_held_key_repeats_past_a_modifier_but_not_a_shortcut_or_a_lost_keyboard() {
        let (mut app, _dir, mut queue, mock) =
            App::test_app_with_wire(&field_with_on_key("on_change = function(t) log[#log + 1] = t end"));
        enter(&mut app, &mut queue, &mock, "bar@TEST");
        let key = |name: &str| KeyEvent { raw_code: name.as_bytes()[0].into(), ..parse_combo(name).unwrap().0 };
        press(&mut app, &queue, key("a"));
        compositor_repeats(&mut app, &queue, key("b"));
        press(&mut app, &queue, key("Shift_L"));
        compositor_repeats(&mut app, &queue, key("a"));
        leave(&mut app, &queue, "bar@TEST");
        enter(&mut app, &mut queue, &mock, "bar@TEST");
        compositor_repeats(&mut app, &queue, key("a"));
        assert_eq!(app.lua_log(), ["", "a", "aa"]);

        press(&mut app, &queue, key("a"));
        app.held.ctrl = true;
        press(&mut app, &queue, KeyEvent { raw_code: 47, ..key("v") });
        app.held.ctrl = false;
        compositor_repeats(&mut app, &queue, key("a"));
        assert_eq!(app.lua_log(), ["", "a", "aa", "aaa"], "a shortcut the field takes ends the repeat");
    }

    /// Tab from a multiline field: a chord reaches `on_key` and moves nothing, plain and Shift+Tab move.
    #[test]
    fn a_tab_chord_reaches_on_key_and_moves_no_focus() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"log = {}
            local function field(name) return textfield { width = 100, height = 20, multiline = true, autofocus = name == "a",
                focused = focused(name), on_change = function() end } end
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 80, keyboard_interactivity = "on_demand",
                on_key = function(key) log[#log + 1] = key.name end, child = column { children = { field("a"), field("b"), field("c") } } }"#,
        );
        enter(&mut app, &mut queue, &mock, "bar@TEST");
        app.repeat_info = Some(Default::default());
        let none = Held::default();
        for held in [Held { ctrl: true, ..none }, Held { alt: true, ..none }, Held { logo: true, ..none }] {
            app.held = held;
            press(&mut app, &queue, parse_combo("Tab").unwrap().0);
            assert!(is_focused(&app, "a"));
            app.held = none;
            app.fire_due_repeat();
            assert!(is_focused(&app, "a"), "nor when it repeats with the modifier let go");
        }
        assert_eq!(app.lua_log(), ["Tab"; 6]);
        press(&mut app, &queue, parse_combo("Tab").unwrap().0);
        assert!(is_focused(&app, "b"));
        app.fire_due_repeat();
        assert!(is_focused(&app, "c"), "a held plain Tab goes on moving");
        app.held.shift = true;
        press(&mut app, &queue, parse_combo("ISO_Left_Tab").unwrap().0);
        assert!(is_focused(&app, "b"));
        assert_eq!(app.lua_log(), ["Tab"; 6]);
    }

    /// A `bar` with one `autofocus` field, logging what its `on_key` hears.
    fn field_with_on_key(field: &str) -> String {
        format!(
            r#"log = {{}}
            return panel {{ id = "bar", layer = "top", output = "TEST", width = 200, height = 40, keyboard_interactivity = "on_demand",
                on_key = function(key) log[#log + 1] = key.name .. ":" .. tostring(key.text) end,
                child = textfield {{ width = 100, height = 20, autofocus = true, {field} }} }}"#
        )
    }

    /// A move held for the turn's end is heard before the key that came after it, modifiers and all.
    #[test]
    fn a_drags_move_is_heard_before_the_key_after_it() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"log = {}
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 40, keyboard_interactivity = "on_demand",
                on_key = function(key) log[#log + 1] = key["repeat"] and "repeat" or "press" end,
                on_key_release = function() log[#log + 1] = "release" end,
                child = rect { width = 200, height = 40, on_drag = function(_, p, phase, held)
                    log[#log + 1] = phase .. " " .. p.x .. (held.shift and " shift" or "") end } }"#,
        );
        enter(&mut app, &mut queue, &mock, "bar@TEST");
        app.held.shift = true;
        let key = parse_combo("a").unwrap().0;
        let at = |app: &mut App, x: f64, kind| app.pointer_event(0, (x, 10.0), &kind, false);
        at(&mut app, 10.0, PointerEventKind::Press { time: 0, button: 0x110, serial: 1 });
        at(&mut app, 20.0, PointerEventKind::Motion { time: 1 });
        press(&mut app, &queue, key.clone());
        at(&mut app, 30.0, PointerEventKind::Motion { time: 2 });
        compositor_repeats(&mut app, &queue, key.clone());
        at(&mut app, 40.0, PointerEventKind::Motion { time: 3 });
        let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
        KeyboardHandler::release_key(&mut app, &conn, &qh, &keyboard, 0, key.clone());
        app.held.shift = false;
        app.end_drag_batch();
        let log = app.lua_log().join(", ");
        assert_eq!(log, "start 10.0 shift, move 20.0 shift, press, move 30.0 shift, repeat, move 40.0 shift, release");
    }

    /// Shift before a capital keeps the typing run; a key the field leaves to the config ends it, as Up does
    /// on a multiline field's first row.
    #[test]
    fn a_modifier_keeps_an_undo_step_and_any_other_unused_key_ends_it() {
        for (multiline, between, undone) in
            [(false, "Shift_L", ""), (false, "Down", "a"), (false, "F5", "a"), (true, "Up", "a")]
        {
            let field = format!("multiline = {multiline}, on_change = function(t) log[#log + 1] = t end");
            let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(&field_with_on_key(&field));
            enter(&mut app, &mut queue, &mock, "bar@TEST");
            let steps = ["a", between, "b", "ctrl+z"].map(|key| shared::InputStep::Key(key.into())).to_vec();
            app.inject_input(&shared::Inject { surface: "bar".into(), steps }).unwrap();
            assert_eq!(app.lua_log().last().map(String::as_str), Some(undone), "{between}");
        }
    }

    /// The main loop's two focus phases, run by hand: a resolve that hides the focused field drops it
    /// before the turn's end, which searches only while the keyboard is here.
    #[test]
    fn a_resolve_drops_a_hidden_field_and_the_turn_end_searches_only_under_the_keyboard() {
        use crate::wayland::main_loop::{settle_focus_after_resolve, settle_focus_after_turn};
        let (mut app, _dir) = launcher(r#""on_demand""#);
        assert!(!settle_focus_after_turn(&mut app), "no search without the keyboard");
        app.focus.keyboard = Some("launcher@TEST".into());
        turn(&mut app, "open:set(true)");
        assert!(is_focused(&app, "a"));
        app.run_lua("open:set(false)");
        assert!(app.focus.control.is_some(), "a resolve alone moves no focus");
        settle_focus_after_resolve(&mut app);
        assert!(app.focus.control.is_none());
        assert!(settle_focus_after_turn(&mut app), "the keyboard is here and no secure field holds it");
    }

    /// The panel the cases below drive: a hidden node, a `Join` row that shows the prompt, a plain field and
    /// a password field, 20 px each. `shown`, `busy` and `open` show the prompt, disable it and show the panel.
    #[derive(Clone, Copy)]
    struct Bar<'a> {
        /// More properties of the panel, and of the plain field.
        panel: &'a str,
        plain: &'a str,
        /// The node in the password field's place.
        password: &'a str,
        /// A popup beside the panel.
        popup: &'a str,
    }

    const BAR: Bar = Bar { panel: "", plain: "", password: PROMPT, popup: "nil" };
    const PROMPT: &str = r#"password("lock", { visible = shown, disabled = busy })"#;
    const AUTO: Bar = Bar { plain: "autofocus = true,", ..BAR };

    #[derive(Clone, Copy)]
    enum Step<'a> {
        Enter,
        /// The keyboard arrives with this key right behind it, in one turn.
        EnterTyping(&'a str),
        Leave,
        /// The compositor closes the popup.
        Dismiss,
        /// A left click this far down the panel.
        Click(f64),
        /// The halves of a click, each its own turn, and motion between them.
        Press(f64),
        /// The press that brings the keyboard, `enter` in the same turn: behind it as on niri, or ahead.
        PressEnter(f64),
        EnterPress(f64),
        Move(f64),
        Lift(f64),
        /// A key pressed on the keyboard, held until the next one.
        Key(&'a str),
        /// The held key repeats, if it still does.
        Repeat,
        Release(&'a str),
        /// `mantle input key`.
        Inject(&'a str),
        /// Text an input method commits.
        Ime(&'a str),
        Lua(&'a str),
    }
    use Step::*;

    /// How far down the panel each node is.
    const JOIN: f64 = 10.0;
    const PLAIN: f64 = 30.0;
    const PASSWORD: f64 = 50.0;
    const BELOW: f64 = 70.0;
    const EMPTY: f64 = 190.0;

    const A: Step = Key("a");
    const TAB: Step = Key("Tab");
    const ESCAPE: Step = Key("Escape");
    const RETURN: Step = Key("Return");
    const BACKTAB: Step = Key("ISO_Left_Tab");
    const X: Step = Key("x");
    const Y: Step = Key("y");
    const Z: Step = Key("z");

    const SHOW: Step = Lua("shown:set(true)");
    const HIDE: Step = Lua("shown:set(false)");
    const CLOSE: Step = Lua("open:set(false)");
    const OPEN: Step = Lua("open:set(true)");
    /// `keyboard_interactivity`; turned on, it arms `autofocus` with no keyboard here yet.
    const OFF: Step = Lua("mode:set('none')");
    const ON: Step = Lua("mode:set('on_demand')");
    const CHECK: Step = Lua("busy:set(true)");
    const CHECKED: Step = Lua("busy:set(false)");

    /// What a case is called, its panel, what happens to it, then all that Lua logged and the password field
    /// with the keys: its target's name, else its capability, and how many characters it holds.
    type Case<'a> = (&'a str, Bar<'a>, &'a [Step<'a>], &'a [&'a str], &'a str);

    /// Runs each case and fails with every one that ended otherwise.
    #[track_caller]
    fn check(cases: &[Case]) {
        let mut wrong = String::new();
        for (name, bar, steps, log, password) in cases {
            let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(&bar.config());
            let panel = app.surfaces.iter().position(|s| s.surface_id == "bar@TEST").unwrap();
            app.set_surface_size(panel, (200, 200));
            app.repeat_info = Some((std::time::Duration::from_secs(3600), std::time::Duration::from_secs(3600)));
            end_turn(&mut app, panel);
            for step in *steps {
                run(&mut app, &mut queue, &mock, *step);
                end_turn(&mut app, panel);
            }
            let ended = (app.lua_log(), armed_password(&app));
            if ended != (log.iter().map(|line| line.to_string()).collect(), password.to_string()) {
                wrong += &format!("\n{name}: ended with {ended:?}, not {:?}", (log, password));
            }
        }
        assert!(wrong.is_empty(), "{wrong}");
    }

    /// The panel with an `autofocus` plain field, and `password` in the password field's place.
    fn auto_with(password: &str) -> Bar<'_> {
        Bar { password, ..AUTO }
    }

    /// A popup under the panel that shows with the prompt and holds `child`.
    fn popup(child: &str) -> String {
        format!(
            r#"popup {{ id = "menu", parent = "bar", anchor_rect = {{ x = 0, y = 0, width = 10, height = 10 }},
                width = 100, height = 40, grab = false, visible = shown, child = {child} }}"#
        )
    }

    impl Bar<'_> {
        fn config(&self) -> String {
            let Bar { panel, plain, password, popup } = self;
            format!(
                r#"log, label = {{}}, state("label", "mail")
                shown, busy, open = state("shown", false), state("busy", false), state("open", true)
                mode = state("mode", "on_demand")
                function add(line) log[#log + 1] = line end
                function field(props) props.width, props.height = 100, 20 return textfield(props) end
                -- For the capability `to`, else for the stored secret of that name.
                function password(to, props)
                    local actions = {{ lock = "authenticate", polkit = "authenticate", network = "connect" }}
                    props.secure_submit = actions[to] and {{ capability = to, action = actions[to] }}
                        or {{ capability = "secrets", action = "store", name = to }}
                    return field(props)
                end
                return {{ panel {{ id = "bar", layer = "top", output = "TEST", width = 200, height = 200, visible = open,
                    keyboard_interactivity = mode, {panel} child = column {{ children = {{
                        rect {{ width = 100, height = 20, visible = false }},
                        rect {{ width = 100, height = 20, accessible_name = "Join",
                            on_click = function() add("row") shown:set(true) end }},
                        textfield {{ width = 100, height = 20, {plain}
                            on_change = function(text) add(text) label:set(text) end }},
                        {password} }} }} }}, {popup} }}"#
            )
        }
    }

    fn run(app: &mut App, queue: &mut EventQueue<App>, mock: &MockWayland, step: Step) {
        // A code of its own, as each key of a keyboard has.
        let key = |name| {
            let event = parse_combo(name).unwrap().0;
            KeyEvent { raw_code: event.keysym.raw(), ..event }
        };
        match step {
            Enter => enter(app, queue, mock, "bar@TEST"),
            EnterTyping(name) => {
                enter(app, queue, mock, "bar@TEST");
                press(app, queue, key(name));
            }
            Leave => leave(app, queue, "bar@TEST"),
            Dismiss => {
                let popup = app.surfaces.iter().find_map(|surface| match &surface.role {
                    TrackedRole::Popup { popup, .. } => popup.clone(),
                    _ => None,
                });
                let (conn, qh) = (app.conn.clone(), queue.handle());
                PopupHandler::done(app, &conn, &qh, &popup.unwrap());
            }
            Click(y) => {
                run(app, queue, mock, Press(y));
                run(app, queue, mock, Lift(y));
            }
            Press(y) => {
                app.pointer_event(0, (10.0, y), &PointerEventKind::Press { time: 0, button: 0x110, serial: 1 }, false);
            }
            PressEnter(y) => {
                run(app, queue, mock, Press(y));
                run(app, queue, mock, Enter);
            }
            EnterPress(y) => {
                run(app, queue, mock, Enter);
                run(app, queue, mock, Press(y));
            }
            Move(y) => app.pointer_event(0, (10.0, y), &PointerEventKind::Motion { time: 1 }, false),
            Lift(y) => {
                app.pointer_event(
                    0,
                    (10.0, y),
                    &PointerEventKind::Release { time: 2, button: 0x110, serial: 2 },
                    false,
                );
            }
            Key(name) => press(app, queue, key(name)),
            Repeat => {
                if let Some((_, due)) = &mut app.repeating {
                    *due = Some(std::time::Instant::now());
                }
                app.fire_due_repeat();
            }
            Release(name) => {
                let (conn, qh, keyboard) = (app.conn.clone(), queue.handle(), app.keyboard.clone().unwrap());
                KeyboardHandler::release_key(app, &conn, &qh, &keyboard, 0, key(name));
            }
            Inject(name) => app.inject_key("bar@TEST", &key(name), (false, false)).unwrap(),
            Ime(text) => {
                app.apply_ime_edit((0, 0), Some(text));
            }
            Lua(code) => app.client.lua().load(code).exec().unwrap(),
        }
    }

    /// What the main loop does after each event, as far as focus goes.
    fn end_turn(app: &mut App, panel: usize) {
        app.client.re_resolve_if_dirty();
        app.apply_focus_request();
        app.apply_field_actions();
        crate::wayland::main_loop::settle_focus_after_resolve(app);
        app.apply_resolved_surface_state();
        app.map_on_configure(panel);
        crate::wayland::main_loop::settle_focus_after_turn(app);
    }

    fn armed_password(app: &App) -> String {
        let Some(field) = app.focus.secure.as_ref() else { return String::new() };
        let name = field.target.name.as_deref().unwrap_or(field.target.action.capability().as_str());
        match app.field_focus_for(&field.surface_id) {
            Some(layout::paint::FieldFocus::Masked { filled, .. }) => format!("{name}:{filled}"),
            _ => format!("{name}, not drawn"),
        }
    }

    #[test]
    fn a_held_tab_goes_on_moving_where_nothing_hears_keys() {
        check(&[
            ("on to the plain field", BAR, &[Enter, TAB, Repeat, A], &["a"], ""),
            ("and past it", BAR, &[Enter, TAB, Repeat, Repeat, A], &[], ""),
        ]);
    }

    #[test]
    fn a_callback_that_hides_the_prompt_can_give_a_field_the_keys() {
        let bar = Bar {
            plain: r#"focus_target = focus_target("search"),"#,
            password: r#"(function()
                local function cancel() shown:set(false) focus_target("search"):request() end
                return column { children = {
                    rect { width = 100, height = 20, on_click = cancel },
                    password("lock", { visible = shown, on_cancel = cancel }) } }
            end)()"#,
            ..BAR
        };
        check(&[
            ("a button's on_click", bar, &[SHOW, Enter, Click(PASSWORD), A], &["a"], ""),
            ("the field's on_cancel", bar, &[SHOW, Enter, ESCAPE, A], &["a"], ""),
        ]);
    }

    #[test]
    fn on_press_can_give_a_field_the_keys_and_select_its_text() {
        let with = |handler: &str| {
            format!(
                r#"rect {{ width = 100, height = 20, {handler} = function() add("ran") focus_target("search"):request() end }}"#
            )
        };
        let (press, click) = (with("on_press"), with("on_click"));
        // The press's own window has closed by the drag's "start".
        let drag = with("on_press = function() end, on_drag");
        let select = r#"rect { width = 100, height = 20, on_press = function()
            local search = focus_target("search") search:request() search:select_all() end }"#;
        let bar = |password| Bar { plain: r#"focus_target = focus_target("search"),"#, password, ..BAR };
        let (press, click, drag, select) = (bar(&press), bar(&click), bar(&drag), bar(select));
        let at = PASSWORD;
        check(&[
            ("before the release", press, &[Enter, Press(at), A], &["ran", "a"], ""),
            ("after it", press, &[Enter, Press(at), Lift(at), A], &["ran", "a"], ""),
            ("dragged off", press, &[Enter, Press(at), Move(EMPTY), Lift(EMPTY), A], &["ran", "a"], ""),
            ("enter right behind the press", press, &[PressEnter(at), Lift(at), A], &["ran", "a"], ""),
            ("enter right ahead of the press", press, &[EnterPress(at), Lift(at), A], &["ran", "a"], ""),
            ("typing replaces what it selected", select, &[Enter, Click(PLAIN), A, Press(at), X], &["a", "x"], ""),
            ("on_click", click, &[Press(at), Enter, Lift(at), A], &["ran", "a"], ""),
            ("on_drag", drag, &[Enter, Click(at), A], &["ran", "ran"], ""),
            ("enter a turn after the press", press, &[Press(at), Enter, Lift(at), A], &["ran"], ""),
        ]);
    }

    /// ADR-0085 decision 5.
    #[test]
    fn a_plain_field_the_user_chose_keeps_the_keys_beside_a_shown_password_field() {
        // A stored secret may be named after the label typed beside it.
        let named = Bar {
            password: r#"field { visible = shown,
            secure_submit = { capability = "secrets", action = "store", name = label } }"#,
            ..BAR
        };
        check(&[
            ("chosen by Tab", BAR, &[SHOW, Enter, BACKTAB, A], &["a"], ""),
            ("chosen by a click", BAR, &[SHOW, Enter, Click(PLAIN), A], &["a"], ""),
            ("the click brings the keyboard", BAR, &[SHOW, Click(PLAIN), Enter, A], &["a"], ""),
            ("Tab goes on to a button", BAR, &[SHOW, Enter, Click(PLAIN), BACKTAB, A], &[], ""),
            ("the password field's name changes", named, &[SHOW, Enter, Click(PLAIN), A], &["a"], ""),
            ("a click on the waiting autofocus field", AUTO, &[OFF, ON, SHOW, Click(PLAIN), Enter, A], &["", "a"], ""),
            ("not one that only waited", AUTO, &[OFF, ON, SHOW, Enter, A], &[""], "lock:1"),
            ("until a click elsewhere", BAR, &[SHOW, Enter, Click(PLAIN), Click(EMPTY), A], &[], "lock:1"),
            ("until the prompt shows again", BAR, &[SHOW, Enter, Click(PLAIN), HIDE, SHOW, A], &[], "lock:1"),
            ("chosen again beside it", BAR, &[SHOW, Enter, Click(PLAIN), HIDE, SHOW, Click(PLAIN), A], &["a"], ""),
            ("until the keyboard is back", BAR, &[SHOW, Enter, Click(PLAIN), Leave, Enter, A], &[], "lock:1"),
            ("until the panel shows again", BAR, &[SHOW, Enter, Click(PLAIN), CLOSE, OPEN, Enter, A], &[], "lock:1"),
        ]);
    }

    #[test]
    fn a_password_field_that_appears_takes_the_keys_and_gives_them_back() {
        check(&[
            ("from the row that showed it", BAR, &[Enter, Click(JOIN), A, Key("space")], &["row"], "lock:2"),
            ("from a field", BAR, &[Enter, Click(PLAIN), X, SHOW, A], &["x"], "lock:1"),
            // Shift+Tab goes on from the field to the row, which shows the prompt again.
            (
                "back once it hides",
                BAR,
                &[Enter, Click(PLAIN), SHOW, HIDE, Y, BACKTAB, RETURN],
                &["y", "row"],
                "lock:0",
            ),
            (
                "or during a check",
                BAR,
                &[Enter, Click(PLAIN), SHOW, CHECK, HIDE, Y, BACKTAB, RETURN],
                &["y", "row"],
                "",
            ),
            ("but not to a field Tab left", BAR, &[SHOW, Enter, Click(PLAIN), X, TAB, HIDE, Y], &["x"], ""),
            ("not when only enabled", BAR, &[SHOW, CHECK, Enter, Click(PLAIN), A, CHECKED, X], &["a", "ax"], ""),
        ]);
    }

    /// `z` is typed while the password field is disabled, its last answer being checked: no plain field gets it,
    /// and the password field has the keys back afterwards.
    #[test]
    fn a_password_field_being_checked_keeps_the_keys_from_plain_fields() {
        let (first, second) = (Click(PASSWORD), Click(BELOW));
        let both_busy = auto_with(
            r#"column { children = {
                password("lock", { disabled = busy, on_cancel = function() add("first") end }),
                password("lock", { disabled = busy, on_cancel = function() add("second") end }) } }"#,
        );
        let one_busy = auto_with(
            r#"column { children = {
                password("first", { disabled = busy }), password("second", {}) } }"#,
        );
        // Inserting the spinner gives the field, which has no `id`, another node.
        let rebuilt = auto_with(
            r#"column { children = busy:map(function(b)
                local field = password("lock", { visible = shown, disabled = b })
                return b and { rect { width = 10, height = 10 }, field } or { field } end) }"#,
        );
        let stand_in = auto_with(
            r#"column { children = {
                password("lock", { visible = busy:map(function(b) return not b end) }),
                password("lock", { visible = busy, disabled = true }) } }"#,
        );
        check(&[
            ("armed, no autofocus", BAR, &[SHOW, Enter, CHECK, Z, CHECKED, A], &[], "lock:1"),
            ("armed", AUTO, &[SHOW, Enter, CHECK, Z, Ime("z"), CHECKED, A], &[], "lock:1"),
            ("reached by Tab", AUTO, &[SHOW, Enter, Click(PLAIN), X, TAB, CHECK, Z, CHECKED, A], &["x"], "lock:1"),
            ("over the plain field", BAR, &[Enter, Click(PLAIN), X, SHOW, CHECK, Z, CHECKED, A], &["x"], "lock:1"),
            ("a button keeps the focus", BAR, &[SHOW, Enter, Click(JOIN), CHECK, Z, CHECKED, A], &["row"], "lock:0"),
            ("interactivity turns on", AUTO, &[SHOW, Enter, CHECK, OFF, ON, Enter, Z, CHECKED, A], &[], "lock:1"),
            // Both for the same thing: Escape tells which one has the keys.
            ("two fields", both_busy, &[Enter, second, CHECK, Z, CHECKED, ESCAPE], &["", "second"], "lock:0"),
            (
                "two fields, a key injected while away",
                both_busy,
                &[Enter, second, CHECK, Leave, CHECKED, Inject("F1"), Enter, ESCAPE],
                &["", "second"],
                "lock:0",
            ),
            ("two fields, one busy", one_busy, &[Enter, first, CHECK, Z, CHECKED, A], &[""], "first:1"),
            ("other pressed", one_busy, &[Enter, first, CHECK, second, CHECKED, Leave, Enter, A], &["", "", "a"], ""),
            ("rebuilt", rebuilt, &[SHOW, Enter, CHECK, Z, CHECKED, A], &[], "lock:1"),
            ("rebuilt, Tab on a button", rebuilt, &[SHOW, Enter, CHECK, TAB, CHECKED, A], &[], "lock:0"),
            ("a disabled field stands in", stand_in, &[Enter, CHECK, Z, CHECKED, A], &[], "lock:1"),
        ]);
    }

    /// The check ends, or something else takes the keys; `z` is held down since the check.
    #[test]
    fn a_password_field_being_checked_lets_the_keys_go() {
        let polkit = auto_with(
            r#"column { children = {
                password("lock", { disabled = busy }), password("polkit", { visible = shown }) } }"#,
        );
        check(&[
            ("a click on the plain field", BAR, &[SHOW, Enter, CHECK, Z, Click(PLAIN), Repeat, A], &["a"], ""),
            // The click on the row stopped the `autofocus` field, so only `enter` arms it again.
            (
                "hidden while the keyboard is away",
                AUTO,
                &[Enter, Click(JOIN), CHECK, Leave, HIDE, EnterTyping("a")],
                &["", "row", "", "a"],
                "",
            ),
            (
                "hidden once the keyboard is back",
                AUTO,
                &[Enter, Click(JOIN), CHECK, Leave, Enter, Z, HIDE, Repeat, A],
                &["", "row", "", "a"],
                "",
            ),
            ("another prompt, pressed", polkit, &[Enter, SHOW, Click(BELOW), CHECK, Click(PLAIN), A], &["a"], ""),
            ("another prompt appears", polkit, &[Enter, CHECK, SHOW, A], &[], "polkit:1"),
            ("another prompt, from a button", polkit, &[Enter, CHECK, TAB, SHOW, A], &[], "polkit:1"),
        ]);
    }

    /// One field per network, only the selected one shown: the next is another request, not the first rebuilt.
    #[test]
    fn a_password_field_of_another_row_takes_the_keys_from_the_row_that_showed_it() {
        let networks = |to: &str, children: &str| {
            format!(
                r#"(function()
                    local selected = state("selected", "a")
                    local function network(name)
                        local row = rect {{ width = 100, height = 20, accessible_name = name,
                            on_click = function() add(name) selected:set(name) end }}
                        local function answer(shown)
                            return password({to}, {{ visible = shown, disabled = name == "a" and busy }}) end
                        return column {{ children = {children} }}
                    end
                    return column {{ children = {{ network("a"), network("b") }} }}
                end)()"#
            )
        };
        let hidden = "{ row, answer(selected:map(function(s) return s == name end)) }";
        let built = "selected:map(function(s) return s == name and { row, answer(true) } or { row } end)";
        let named = networks("name", built);
        let unnamed_hidden = networks(r#""network""#, hidden);
        let unnamed_built = networks(r#""network""#, built);
        let with = |password| Bar { password, ..BAR };
        let row_b = 90.0;
        check(&[
            ("named", with(&named), &[Enter, CHECK, Click(row_b), X], &["b"], "b:1"),
            ("unnamed, hidden", with(&unnamed_hidden), &[Enter, CHECK, Click(row_b), X], &["b"], "network:1"),
            ("unnamed, no check", with(&unnamed_built), &[Enter, TAB, RETURN, X], &["b"], "network:1"),
        ]);
    }

    /// The same prompt stands on every output.
    #[test]
    fn the_keyboard_moving_to_another_copy_of_a_checked_password_field_types_in_no_plain_field() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"log, busy = {}, state("busy", false)
            local function bar(id) return panel { id = id, layer = "top", output = "TEST", width = 200, height = 80,
                keyboard_interactivity = "on_demand", child = column { children = {
                    textfield { width = 100, height = 20, autofocus = true, on_change = function(t) log[#log + 1] = t end },
                    textfield { width = 100, height = 20, disabled = busy,
                        secure_submit = { capability = "lock", action = "authenticate" } } } } } end
            return { bar("bar"), bar("other") }"#,
        );
        for index in 0..2 {
            app.set_surface_size(index, (200, 80));
            app.map_on_configure(index);
        }
        app.client.re_resolve_if_dirty();
        enter(&mut app, &mut queue, &mock, "bar@TEST");
        turn(&mut app, "busy:set(true)");
        leave(&mut app, &queue, "bar@TEST");
        enter(&mut app, &mut queue, &mock, "other@TEST");
        crate::wayland::main_loop::settle_focus_after_turn(&mut app);
        press(&mut app, &queue, parse_combo("z").unwrap().0);
        turn(&mut app, "busy:set(false)");
        assert_eq!(app.focus.secure.as_ref().map(|field| field.surface_id.as_str()), Some("other@TEST"));
        assert_eq!(app.lua_log(), [""; 0]);
    }

    /// Left for another field, the `autofocus` one waits as if clicked away from, and resumes its draft once
    /// that field is gone. Shown again, it starts anew: `on_change` hears the empty text.
    #[test]
    fn the_autofocus_field_keeps_its_draft_while_a_second_field_has_the_keys() {
        let second = |more: &str| format!("field {{ on_change = function() end, {more} }}");
        let built = format!(
            "column {{ children = shown:map(function(s) return {{ s and {} or nil }} end) }}",
            second("on_submit = function() shown:set(false) end")
        );
        let (plain, disabled, cancelled) =
            (second(""), second("disabled = busy"), second("on_cancel = function() end"));
        let hiding = Bar { plain: "autofocus = true, visible = shown,", password: &plain, ..BAR };
        let popup = popup(&plain);
        let in_popup = Bar { password: "nil", popup: &popup, ..AUTO };
        check(&[
            ("a click past it", hiding, &[SHOW, Enter, X, Click(PASSWORD), Click(EMPTY), Y], &["", "x"], ""),
            ("shown again", hiding, &[SHOW, Enter, X, Click(PASSWORD), Click(EMPTY), HIDE, SHOW], &["", "x", ""], ""),
            ("turned on again", hiding, &[SHOW, Enter, X, Click(PASSWORD), Click(EMPTY), OFF, ON], &["", "x", ""], ""),
            ("submit removes the second", auto_with(&built), &[SHOW, Enter, X, TAB, RETURN, Y], &["", "x", "xy"], ""),
            ("the second is disabled", auto_with(&disabled), &[Enter, X, TAB, CHECK, Y], &["", "x", "xy"], ""),
            ("the second's popup closes", in_popup, &[SHOW, Enter, X, TAB, HIDE, Y], &["", "x", "xy"], ""),
            ("Escape leaves the second", auto_with(&cancelled), &[Enter, X, TAB, ESCAPE, Y], &["", "x", "xy"], ""),
        ]);
    }

    /// ADR-0102 decision 2: an `on_demand` panel's upkeep must not hand the field Escape left the keys back
    /// before the next `enter` (#146). Hidden, or in a popup closed, it arms again when shown.
    #[test]
    fn a_field_escape_left_waits_for_the_next_enter_or_to_be_shown_again() {
        let popup = popup("field { autofocus = true, on_cancel = function() end, on_change = add }");
        let in_popup = Bar { password: "nil", popup: &popup, ..BAR };
        let plain = "autofocus = true, visible = shown, on_cancel = function() end,";
        let bar = Bar { plain, password: "nil", ..BAR };
        check(&[
            ("it waits", bar, &[SHOW, Enter, ESCAPE, A], &[""], ""),
            ("the next enter", bar, &[SHOW, Enter, ESCAPE, Enter, A], &["", "", "a"], ""),
            ("shown again", bar, &[SHOW, Enter, ESCAPE, HIDE, SHOW, A], &["", "", "a"], ""),
            ("its popup shown again", in_popup, &[SHOW, Enter, ESCAPE, HIDE, SHOW, A], &["", "", "a"], ""),
        ]);
    }

    /// A password retyped while the last one is checked reaches Lua no more than one typed into the field.
    #[test]
    fn on_key_hears_nothing_while_a_password_is_checked() {
        let bar = Bar {
            panel: r#"on_escape = function() add("escape") end, on_key = function(key) add(key.name) end,
                on_key_release = function(key) add("-" .. key.name) end,"#,
            ..BAR
        };
        let popup = popup(PROMPT);
        let in_popup = Bar { password: "nil", popup: &popup, ..bar };
        let f1 = Key("F1");
        check(&[
            (
                "only the key offered before the prompt is released",
                bar,
                &[Enter, f1, SHOW, CHECK, Z, Repeat, Release("z"), Release("F1"), HIDE, X],
                &["F1", "-F1", "x"],
                "",
            ),
            ("Escape and a button", bar, &[SHOW, Enter, CHECK, ESCAPE, TAB, RETURN], &["escape", "row"], ""),
            // `mantle input key` needs no `enter`: only a check still going on keeps it from the panel.
            ("injected", bar, &[SHOW, Enter, CHECK, Leave, Inject("F1")], &[], ""),
            ("injected, hidden", bar, &[SHOW, Enter, CHECK, Leave, HIDE, Inject("F1")], &["F1", "-F1"], ""),
            ("injected, checked", bar, &[SHOW, Enter, CHECK, Leave, CHECKED, Inject("F1")], &["F1", "-F1"], ""),
            ("injected, closed", bar, &[SHOW, Enter, CHECK, CLOSE, Inject("F1")], &["F1", "-F1"], ""),
            ("injected, dismissed", in_popup, &[SHOW, Enter, CHECK, Leave, Dismiss, Inject("F1")], &["F1", "-F1"], ""),
        ]);
    }
}
