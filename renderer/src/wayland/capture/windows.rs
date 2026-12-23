//! Exact window ids for ext capture sources. No title or app-id matching.

use wayland_client::Dispatch;
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;

use shared::state::windows::capture_id;

use super::*;
use protocol::{
    hyprland_toplevel_mapping_manager_v1::HyprlandToplevelMappingManagerV1,
    hyprland_toplevel_window_mapping_handle_v1::{self, HyprlandToplevelWindowMappingHandleV1},
};

// The extension is not in wayland-protocols. Its XML retains the upstream license.
#[allow(unused_imports, clippy::all)]
mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::ext::foreign_toplevel_list::v1::client::*;
    use wayland_protocols_wlr::foreign_toplevel::v1::client::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::foreign_toplevel_list::v1::client::__interfaces::*;
        use wayland_protocols_wlr::foreign_toplevel::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/hyprland-toplevel-mapping-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/hyprland-toplevel-mapping-v1.xml");
}

struct Toplevel {
    /// What [`capture_id`] names it by: Hyprland's address, else its ext identifier.
    id: Option<String>,
    mapping: Option<HyprlandToplevelWindowMappingHandleV1>,
}

pub(super) struct Windows {
    pub(super) sources: ExtForeignToplevelImageCaptureSourceManagerV1,
    /// Hyprland alone, whose window ids are not its ext identifiers.
    mapping: Option<HyprlandToplevelMappingManagerV1>,
    _list: ExtForeignToplevelListV1,
    toplevels: HashMap<ExtForeignToplevelHandleV1, Toplevel>,
}

impl Windows {
    pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<App>) -> Option<Self> {
        let mapping = globals.bind(qh, 1..=1, ()).ok();
        let sources = globals.bind(qh, 1..=1, ()).ok()?;
        let list = globals.bind(qh, 1..=1, ()).ok()?;
        Some(Self { mapping, sources, _list: list, toplevels: HashMap::new() })
    }

    pub(super) fn handle(&self, window: &str) -> Option<ExtForeignToplevelHandleV1> {
        let id = capture_id(window)?;
        self.toplevels.iter().find_map(|(handle, row)| (row.id.as_deref() == Some(id)).then(|| handle.clone()))
    }
}

impl App {
    /// `handle`'s window is known: starts the captures that waited for it.
    fn name_toplevel(&mut self, handle: &ExtForeignToplevelHandleV1, id: String) {
        let row = self.captures.backend.windows.as_mut().and_then(|windows| windows.toplevels.get_mut(handle));
        let Some(row) = row else { return };
        row.id = Some(id.clone());
        for node in self.captures.sources_of(&id) {
            if self.captures.sources.get(&node).is_some_and(|source| !source.in_flight && !source.failed) {
                self.request_when_due(node);
            }
        }
    }
}

impl CaptureRegistry {
    fn sources_of(&self, id: &str) -> Vec<NodeId> {
        self.sources_where(
            |source| matches!(&source.target, CaptureTarget::Window(window) if capture_id(window) == Some(id)),
        )
    }

    pub(super) fn sources_where(&self, keep: impl Fn(&CaptureSource) -> bool) -> Vec<NodeId> {
        self.sources.iter().filter_map(|(id, source)| keep(source).then_some(*id)).collect()
    }
}

fn address(hi: u32, low: u32) -> String {
    format!("0x{:x}", (u64::from(hi) << 32) | u64::from(low))
}

impl Dispatch<ExtForeignToplevelListV1, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                let Some(windows) = state.captures.backend.windows.as_mut() else {
                    toplevel.destroy();
                    return;
                };
                let mapping =
                    windows.mapping.as_ref().map(|m| m.get_window_for_toplevel(&toplevel, qh, toplevel.clone()));
                windows.toplevels.insert(toplevel, Toplevel { id: None, mapping });
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                if let Some(windows) = state.captures.backend.windows.take() {
                    for (handle, row) in windows.toplevels {
                        if let Some(mapping) = row.mapping {
                            mapping.destroy();
                        }
                        handle.destroy();
                    }
                    windows.mapping.iter().for_each(HyprlandToplevelMappingManagerV1::destroy);
                    windows.sources.destroy();
                }
                proxy.destroy();
                for id in state.captures.sources_where(|source| !source.target.is_output()) {
                    state.captures.stop(id, &mut state.capture_cache);
                }
            }
            _ => {}
        }
    }
    wayland_client::event_created_child!(App, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Closed => {}
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if state.captures.backend.windows.as_ref().is_some_and(|windows| windows.mapping.is_none()) {
                    state.name_toplevel(proxy, identifier);
                }
                return;
            }
            _ => return,
        }
        let row = state.captures.backend.windows.as_mut().and_then(|windows| windows.toplevels.remove(proxy));
        if let Some(row) = row {
            if let Some(mapping) = row.mapping {
                mapping.destroy();
            }
            if let Some(id) = row.id {
                for node in state.captures.sources_of(&id) {
                    state.captures.stop(node, &mut state.capture_cache);
                }
            }
        }
        proxy.destroy();
    }
}

impl Dispatch<HyprlandToplevelWindowMappingHandleV1, ExtForeignToplevelHandleV1> for App {
    fn event(
        state: &mut Self,
        proxy: &HyprlandToplevelWindowMappingHandleV1,
        event: hyprland_toplevel_window_mapping_handle_v1::Event,
        handle: &ExtForeignToplevelHandleV1,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let row = state.captures.backend.windows.as_mut().and_then(|windows| windows.toplevels.get_mut(handle));
        let Some(row) = row else { return };
        if row.mapping.as_ref() != Some(proxy) {
            return;
        }
        row.mapping = None;
        proxy.destroy();
        if let hyprland_toplevel_window_mapping_handle_v1::Event::WindowAddress { address_hi, address: low } = event {
            state.name_toplevel(handle, address(address_hi, low));
        }
    }
}

delegate_noop!(App: HyprlandToplevelMappingManagerV1);
delegate_noop!(App: ExtForeignToplevelImageCaptureSourceManagerV1);

#[cfg(test)]
impl super::tests::Wire {
    /// Binds the window protocols, Hyprland's `mapping` among them or not; returns the toplevel list's id.
    pub(super) fn bind_windows(&mut self, mapping: bool) -> u32 {
        let qh = self.app.queue_handle.clone();
        let registry = self.app.registry_state.registry().clone();
        let list: ExtForeignToplevelListV1 = registry.bind(94, 1, &qh, ());
        let id = list.id().protocol_id();
        self.app.captures.backend.windows = Some(Windows {
            mapping: mapping.then(|| registry.bind(95, 1, &qh, ())),
            sources: registry.bind(96, 1, &qh, ()),
            _list: list,
            toplevels: HashMap::new(),
        });
        id
    }

    /// `list` announces `handle` with a four-byte `identifier`: event 4, a string as its length with
    /// the NUL, then its padded bytes.
    pub(super) fn send_toplevel(&mut self, list: u32, handle: u32, identifier: &[u8; 4]) {
        self.send(list, 0, &[handle]);
        self.send(handle, 4, &[5, u32::from_ne_bytes(*identifier), 0]);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ID, Wire, capture_node, id, session};
    use super::*;

    /// A window target captures once its toplevel's mapping names the address, through the
    /// toplevel's own capture source, and stops for good when the toplevel closes.
    #[test]
    fn a_window_capture_waits_for_its_address_then_stops_when_the_toplevel_closes() {
        let node = capture_node(ID, CaptureTarget::Window("0x10000a11ce".into()), None);
        let mut w = Wire::with(Protocol::Ext, &node);
        let list = w.bind_windows(true);
        let windows = w.app.captures.backend.windows.as_ref().unwrap();
        let (mapping_manager, sources) = (id(windows.mapping.as_ref()), windows.sources.id().protocol_id());
        w.app.request_frame(ID);
        w.settle();
        assert!(w.source().proto.is_none() && !w.source().in_flight, "no such window yet");

        // `ext_foreign_toplevel_list_v1.toplevel` is event 0 with a server id; the mapping's
        // `window_address` is event 0 (high, low); `closed` is the handle's event 0.
        w.send(list, 0, &[0xff00_0000]);
        let mapping = w.app.captures.backend.windows.as_ref().unwrap().toplevels.values().next().unwrap();
        let mapping = id(mapping.mapping.as_ref());
        assert_eq!(w.requests(mapping_manager), [(0, mapping)]);
        w.send(mapping, 0, &[0x10, 0xa11ce]);
        assert_eq!(w.requests(mapping), [(0, 0)], "the answered mapping is destroyed");
        let source = w.requests(sources);
        assert_eq!(source.len(), 1, "a capture source for the toplevel");
        let manager = id(w.app.captures.backend.ext.as_ref());
        let session = session(&w);
        assert_eq!(w.requests(manager), [(0, session)]);
        assert!(w.source().in_flight);

        w.send(0xff00_0000, 0, &[]);
        assert_eq!(w.requests(session), [(1, 0)], "the closed window's session is destroyed");
        assert!(w.source().failed && w.source().proto.is_none());
    }

    /// Off Hyprland the ext identifier is the capture id: a twin's never starts it, and closing the
    /// toplevel stops it.
    #[test]
    fn an_identifier_names_its_window_whole_or_after_the_native_id() {
        for window in ["7f3a", "12:7f3a"] {
            let mut w = Wire::with(Protocol::Ext, &capture_node(ID, CaptureTarget::Window(window.into()), None));
            let toplevels = w.bind_windows(false);
            w.app.request_frame(ID);
            for (handle, identifier) in [(0xff00_0000, b"7f3b"), (0xff00_0001, b"7f3a")] {
                assert!(!w.source().in_flight, "{window}: only its own toplevel starts it");
                w.send_toplevel(toplevels, handle, identifier);
            }
            assert!(w.source().in_flight, "{window}");
            w.send(0xff00_0000, 0, &[]);
            assert!(!w.source().failed, "{window}: the twin closed");
            w.send(0xff00_0001, 0, &[]);
            assert!(w.source().failed && w.source().proto.is_none(), "{window}: closed");
            w.send_toplevel(toplevels, 0xff00_0002, b"7f3a");
            assert!(!w.source().in_flight, "{window}: a reused id revives nothing");
        }
    }
}
