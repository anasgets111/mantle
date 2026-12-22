//! `inhibit_shortcuts`: one `zwp_keyboard_shortcuts_inhibitor_v1` per surface that asks.

use shared::{debug, warn};
use wayland_client::{Dispatch, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::{
    Event, ZwpKeyboardShortcutsInhibitorV1,
};

use super::*;
use crate::layout::node::fields::shortcuts;

impl App {
    /// Holds an inhibitor for the surface at `index` exactly while its property is on, it has a
    /// `wl_surface` and the seat has a keyboard. A second one on a surface is the protocol error
    /// `already_inhibited`; Hyprland raises it even across seats.
    ///
    /// Never follows focus or an `inactive`: niri and sway activate each new inhibitor, so a fresh one
    /// would undo the user's own release.
    pub(super) fn sync_shortcuts_inhibitor(&mut self, index: usize) {
        let tracked = &self.surfaces[index];
        let asks = (self.client.scene().surface(&tracked.surface_id))
            .is_some_and(|tree| shortcuts::inhibit_shortcuts.read(&tree.properties).unwrap_or(false));
        let wanted = tracked.role.wl_surface().filter(|_| asks).and_then(|surface| {
            let manager = self.shortcuts_inhibit.get_or_init(|| self.bind_shortcuts_inhibit()).as_ref()?;
            Some((manager, surface, self.keyboard_seat()?))
        });
        let inhibitor = match (wanted, &tracked.shortcuts_inhibitor) {
            (Some(_), Some(_)) | (None, None) => return,
            (Some((manager, surface, seat)), None) => {
                Some(manager.inhibit_shortcuts(surface, &seat, &self.queue_handle, ()))
            }
            (None, Some(_)) => None,
        };
        if let Some(old) = std::mem::replace(&mut self.surfaces[index].shortcuts_inhibitor, inhibitor) {
            old.destroy();
        }
    }

    /// [`App::sync_shortcuts_inhibitor`] for every surface, when the seat gains or loses its keyboard.
    pub(super) fn sync_shortcuts_inhibitors(&mut self) {
        (0..self.surfaces.len()).for_each(|index| self.sync_shortcuts_inhibitor(index));
    }

    fn bind_shortcuts_inhibit(&self) -> Option<ZwpKeyboardShortcutsInhibitManagerV1> {
        (self.registry_state.bind_one(&self.queue_handle, 1..=1, ()))
            .inspect_err(|err| {
                warn!("`inhibit_shortcuts` does nothing: no zwp_keyboard_shortcuts_inhibit_manager_v1 here ({err})")
            })
            .ok()
    }
}

delegate_noop!(App: ZwpKeyboardShortcutsInhibitManagerV1);

/// Logged only. Lua gets no signal for it: Hyprland always answers `active`, whatever its rules do.
impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for App {
    fn event(
        app: &mut Self,
        proxy: &ZwpKeyboardShortcutsInhibitorV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let held = app.surfaces.iter().find(|tracked| tracked.shortcuts_inhibitor.as_ref() == Some(proxy));
        let Some(tracked) = held else { return };
        let state = if matches!(event, Event::Active) { "inhibited" } else { "restored" };
        debug!("{}: compositor shortcuts {state}", tracked.surface_id);
    }
}

#[cfg(test)]
mod tests {
    use super::super::surface::MapState;
    use super::super::test_support::MockWayland;
    use super::super::*;
    use wayland_client::EventQueue;

    fn set(app: &mut App, queue: &mut EventQueue<App>, code: &str) {
        app.client.lua().load(code).exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        queue.roundtrip(app).unwrap();
    }

    /// The compositor's `wl_seat.capabilities`: a keyboard, or none.
    fn keyboard(app: &mut App, queue: &mut EventQueue<App>, mock: &MockWayland, on: bool) {
        mock.send_seat_keyboard(app, on);
        // Twice: the first delivers the event, the second the requests it caused.
        queue.roundtrip(app).unwrap();
        queue.roundtrip(app).unwrap();
    }

    fn surface(app: &App, id: &str) -> u32 {
        let tracked = app.surfaces.iter().find(|s| s.surface_id == id).unwrap();
        tracked.role.wl_surface().unwrap().id().protocol_id()
    }

    /// [`MockWayland::inhibited`] panics on a second inhibitor for a surface, so each call checks that too.
    #[test]
    fn a_surface_never_holds_two_inhibitors_across_toggle_hide_remap_and_seat_change() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"capture, shown, mode = state("capture", true), state("shown", true), state("mode", "none")
            return {
                panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32, visible = shown,
                    exclusive_zone = false, keyboard_interactivity = mode, inhibit_shortcuts = capture, child = rect {} },
                window { id = "win", inhibit_shortcuts = true, child = rect {} },
            }"#,
        );
        app.apply_resolved_surface_state();
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(mock.inhibited(), (vec![], vec![]), "no keyboard to inhibit yet");

        keyboard(&mut app, &mut queue, &mock, true);
        let (bar, win) = (surface(&app, "bar@TEST"), surface(&app, "win"));
        (0..2).for_each(|_| app.apply_resolved_surface_state());
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(mock.inhibited(), (vec![bar, win], vec![bar, win]), "one each, however often it is applied");

        set(&mut app, &mut queue, "capture:set(false)");
        assert_eq!(mock.inhibited().1, [win]);
        set(&mut app, &mut queue, "capture:set(true)");
        assert_eq!(mock.inhibited(), (vec![bar, win, bar], vec![win, bar]), "again on the same surface");

        set(&mut app, &mut queue, "shown:set(false)");
        assert_eq!(mock.inhibited().1, [win], "hiding destroys it with its surface");
        set(&mut app, &mut queue, "shown:set(true)");
        let reopened = surface(&app, "bar@TEST");
        assert_ne!(reopened, bar);
        assert_eq!(mock.inhibited().1, [win, reopened], "the pass that shows it inhibits before it can map");

        app.surfaces.iter_mut().for_each(|s| s.map_state = MapState::Mapped);
        set(&mut app, &mut queue, r#"mode:set("on_demand")"#);
        let remapped = surface(&app, "bar@TEST");
        assert_ne!(remapped, reopened, "#132 replaces the surface within one pass");
        assert_eq!(mock.inhibited().1, [win, remapped]);

        keyboard(&mut app, &mut queue, &mock, false);
        assert_eq!(mock.inhibited().1, [0u32; 0], "the seat lost its keyboard");
        keyboard(&mut app, &mut queue, &mock, true);
        assert_eq!(mock.inhibited().1, [remapped, win]);

        mock.replace_seat();
        queue.roundtrip(&mut app).unwrap();
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(mock.inhibited().1, [0u32; 0], "the seat is gone");
        keyboard(&mut app, &mut queue, &mock, true);
        assert_eq!(mock.inhibited().1, [remapped, win], "its replacement has a keyboard");
    }

    #[test]
    fn a_config_that_never_asks_never_binds_the_manager() {
        for inhibit in [false, true] {
            let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(&format!(
                r#"return panel {{ id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                    inhibit_shortcuts = {inhibit}, child = rect {{}} }}"#
            ));
            keyboard(&mut app, &mut queue, &mock, true);
            app.apply_resolved_surface_state();
            queue.roundtrip(&mut app).unwrap();
            // `wl_registry.bind` of global 13; the registry is object 2.
            assert_eq!(mock.requests.lock().unwrap().contains(&(2, 0, 13)), inhibit, "inhibit_shortcuts = {inhibit}");
        }
    }
}
