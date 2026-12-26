//! `xdg-activation` tokens: the user's click, passed to the app whose notification was clicked so
//! it may raise its window (ADR-0439).

use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1::{self, XdgActivationTokenV1};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

use super::*;

/// The notification whose action a token is for.
pub(super) struct TokenFor(u32);

impl App {
    /// Answers every `invoke_action` this turn made, in order: with a token once the compositor
    /// sends it, or with none now when no input is behind the call. Runs before surface state is
    /// applied, since a compositor may refuse a token for a surface that closed or lost focus.
    pub(super) fn request_activation_tokens(&mut self) {
        for id in self.client.take_activations() {
            if !self.request_activation_token(id) {
                self.send_activation_token(id, None);
            }
        }
    }

    fn request_activation_token(&self, id: u32) -> bool {
        let armed = self.input_serial.as_ref();
        let Some(serial) = armed.map(|armed| armed.serial).or(self.key_serial) else { return false };
        let Some(manager) = &self.activation else { return false };
        let Some(seat) = self.keyboard_seat().or_else(|| self.seat_state.seats().next()) else { return false };
        let token = manager.get_activation_token(&self.queue_handle, TokenFor(id));
        token.set_serial(serial, &seat);
        // Sway focuses only for a token that names a surface, and wlroots refuses one naming a surface
        // without pointer or keyboard focus, which a touched one may lack.
        let pointed = self.pointer_at.as_ref().map(|(surface, _)| surface);
        let focused = pointed.filter(|at| armed.is_some_and(|armed| armed.instance_id == **at));
        if let Some(focused) = focused.or(self.focus.keyboard.as_ref())
            && let Some(tracked) = self.surfaces.iter().find(|tracked| tracked.surface_id == *focused)
            && let Some(surface) = tracked.role.wl_surface()
        {
            token.set_surface(surface);
        }
        token.commit();
        true
    }

    fn send_activation_token(&self, id: u32, token: Option<String>) {
        if self.outbound_tx.send(RendererFrame::ActivationToken { id, token }).is_err() {
            shared::error!("failed to queue an activation token, the control-socket writer is gone");
        }
    }
}

delegate_noop!(App: XdgActivationV1);

impl Dispatch<XdgActivationTokenV1, TokenFor> for App {
    fn event(
        app: &mut Self,
        proxy: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        &TokenFor(id): &TokenFor,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            proxy.destroy();
            // Hyprland answers a refused request with an empty one.
            app.send_activation_token(id, Some(token).filter(|token| !token.is_empty()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::input::ArmedSerial;
    use super::super::test_support::Wire;
    use super::*;

    const SHELL: &str = r#"
        return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = rect {} }
    "#;

    fn answers(wire: &Wire) -> Vec<(u32, Option<String>)> {
        let frames = wire.mock.outbound_frames();
        frames
            .into_iter()
            .filter_map(|frame| match frame {
                RendererFrame::ActivationToken { id, token } => Some((id, token)),
                _ => None,
            })
            .collect()
    }

    /// The last token's requests, as `(opcode, first argument)`.
    fn token_requests(wire: &Wire) -> Vec<(u16, u32)> {
        let manager = wire.app.activation.as_ref().unwrap().id().protocol_id();
        let Some(&token) = wire.requests(manager, 1).last() else { return Vec::new() };
        let log = wire.mock.requests.lock().unwrap();
        log.iter().filter(|&&(id, _, _)| id == token).map(|&(_, opcode, arg)| (opcode, arg)).collect()
    }

    #[test]
    fn an_invoked_action_is_answered_with_a_token_only_for_real_input() {
        let mut wire = Wire::new(SHELL);
        wire.app.map_on_configure(0);
        let invoke = |wire: &mut Wire, id: u32| {
            let code = format!("mantle.notifications:invoke_action({id}, 'default')");
            wire.app.client.lua().load(code).exec().unwrap();
            wire.app.request_activation_tokens();
            wire.roundtrip();
        };
        invoke(&mut wire, 7);
        assert_eq!(answers(&wire), [(7, None)], "a timer's call is no click");
        assert!(token_requests(&wire).is_empty());

        // (serial, pointer on it, keyboard on it, names the surface): a touched surface may have neither.
        for (serial, pointer, keyboard, named) in
            [(11, true, false, true), (12, false, true, true), (13, false, false, false)]
        {
            let bar = "bar@TEST".to_string();
            wire.app.input_serial = Some(ArmedSerial { serial, instance_id: bar.clone() });
            wire.app.pointer_at = pointer.then(|| (bar.clone(), (1.0, 1.0)));
            wire.app.focus.keyboard = keyboard.then_some(bar);
            invoke(&mut wire, 8);
            assert_eq!(answers(&wire), [(8, Some("token".into()))], "serial {serial}");
            // `set_serial`, then `set_surface` when named, `commit`, and `destroy` once answered.
            let surface = wire.app.surfaces[0].role.wl_surface().unwrap().id().protocol_id();
            let mut expected = vec![(0, serial)];
            expected.extend(named.then_some((2, surface)));
            expected.extend([(3, 0), (4, 0)]);
            wire.roundtrip();
            assert_eq!(token_requests(&wire), expected, "serial {serial}");
        }

        wire.app.input_serial = None;
        wire.app.key_serial = Some(14);
        wire.app.activation = None;
        invoke(&mut wire, 9);
        assert_eq!(answers(&wire), [(9, None)], "a compositor without the protocol");
    }
}
