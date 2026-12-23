//! `zwlr_output_management_v1` and `zwlr_output_power_management_v1` on their own Wayland connection,
//! dispatched like `windows::wlr`. The first lists disabled screens and their modes, which `wl_output`
//! never shows; niri lacks the second. Changes go this way on mango and other wlroots compositors.

use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use shared::{debug, error};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
};

use super::Message;
use super::engine::Event;
use super::model::{Change, Head, Mode, Outcome};

/// One protocol head. `head.enabled` is the wire's word, which mango also clears for a blanked screen.
struct Row {
    proxy: ZwlrOutputHeadV1,
    head: Head,
    modes: Vec<(ZwlrOutputModeV1, Mode)>,
    current: Option<ZwlrOutputModeV1>,
    /// The last one told; a screen that is dark on the wire has none.
    position: Option<(i32, i32)>,
}

/// One `wl_output`, for its power switch.
#[derive(Default)]
struct Panel {
    name: String,
    switch: Option<ZwlrOutputPowerV1>,
    on: Option<bool>,
}

#[derive(Default)]
struct Shared {
    serial: u32,
    rows: Vec<Row>,
    /// By registry global.
    panels: BTreeMap<u32, Panel>,
}

impl Shared {
    fn heads(&self) -> Vec<Head> {
        let heads = self.rows.iter().map(|row| {
            let power = self.panels.values().find(|panel| panel.name == row.head.name).and_then(|panel| panel.on);
            let modes = row.modes.iter().map(|(_, mode)| *mode).collect();
            let current = row.current.as_ref();
            let mode = row.modes.iter().find(|(proxy, _)| Some(proxy) == current).map(|(_, mode)| *mode);
            as_seen(Head { modes, mode, ..row.head.clone() }, power)
        });
        heads.collect()
    }
}

/// What a configuration sets on one lit screen; the compositor leaves the rest.
#[derive(Debug, Default, PartialEq)]
struct Plan {
    mode: Option<Mode>,
    scale: Option<f64>,
    position: Option<(i32, i32)>,
}

/// What a configuration says of `head`, which it must name even unchanged: `None` for off. `heads` are the
/// screens as [`as_seen`]; `head` is as on the wire, `position` where it last was.
fn head_plan(head: &Head, position: Option<(i32, i32)>, heads: &[Head], changes: &[(String, Change)]) -> Option<Plan> {
    let change = changes.iter().find(|(name, _)| *name == head.name).map(|(_, change)| *change).unwrap_or_default();
    let enabled = heads.iter().find(|seen| seen.name == head.name).map_or(head.enabled, |seen| seen.enabled);
    if !change.enabled.unwrap_or(enabled) {
        return None;
    }
    // An off screen has no mode or position for the compositor to fall back on: it would go to 0,0.
    let last = head.mode.or(head.modes.first().copied()).filter(|_| !head.enabled);
    Some(Plan { mode: change.mode.or(last), scale: change.scale, position: position.filter(|_| !head.enabled) })
}

/// A screen that still has a `wl_output` but is off is blanked, not disabled.
fn as_seen(head: Head, power: Option<bool>) -> Head {
    Head { enabled: head.enabled || power == Some(false), power, ..head }
}

pub struct Wlr {
    connection: Connection,
    qh: QueueHandle<Thread>,
    manager: ZwlrOutputManagerV1,
    shared: Arc<Mutex<Shared>>,
}

impl Wlr {
    /// Blocks for the first list of screens. `None` when the compositor lacks the protocol.
    pub fn connect(messages: Sender<Message>) -> Option<Self> {
        let connection = Connection::connect_to_env()
            .inspect_err(|err| error!("failed to connect to the Wayland display for screen settings: {err}"))
            .ok()?;
        let (globals, mut queue) = registry_queue_init::<Thread>(&connection)
            .inspect_err(|err| error!("failed to read the Wayland registry for screen settings: {err}"))
            .ok()?;
        let qh = queue.handle();
        let manager: ZwlrOutputManagerV1 = globals
            .bind(&qh, 1..=4, ())
            .inspect_err(|err| debug!("no screen settings on this compositor: {err}"))
            .ok()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut thread = Thread {
            shared: Arc::clone(&shared),
            switches: globals.bind(&qh, 1..=1, ()).ok(),
            messages,
            batch: false,
            changed: false,
        };
        for global in globals.contents().clone_list().into_iter().filter(|global| global.interface == "wl_output") {
            thread.bind_output(globals.registry(), global.name, global.version, &qh);
        }
        for _ in 0..2 {
            queue
                .roundtrip(&mut thread)
                .inspect_err(|err| error!("the Wayland roundtrip for screen settings failed: {err}"))
                .ok()?;
        }
        thread.report();
        std::thread::spawn(move || {
            while queue.blocking_dispatch(&mut thread).is_ok() {
                thread.report();
            }
            debug!("the screen settings connection closed");
        });
        Some(Self { connection, qh, manager, shared })
    }

    /// One configuration for every change.
    pub fn apply(&self, ticket: u64, heads: &[Head], changes: &[(String, Change)]) {
        let shared = self.shared.lock().expect("outputs mutex poisoned");
        let configuration = self.manager.create_configuration(shared.serial, &self.qh, ticket);
        for row in &shared.rows {
            let current = row.modes.iter().find(|(proxy, _)| Some(proxy) == row.current.as_ref());
            let modes: Vec<Mode> = row.modes.iter().map(|(_, mode)| *mode).collect();
            let head = Head { modes, mode: current.map(|(_, mode)| *mode), ..row.head.clone() };
            match head_plan(&head, row.position, heads, changes) {
                None => configuration.disable_head(&row.proxy),
                Some(Plan { mode, scale, position }) => {
                    let target = configuration.enable_head(&row.proxy, &self.qh, ());
                    if let Some(mode) = mode {
                        match row.modes.iter().find(|(_, offered)| *offered == mode) {
                            Some((proxy, _)) => target.set_mode(proxy),
                            None => target.set_custom_mode(mode.width as i32, mode.height as i32, mode.refresh as i32),
                        }
                    }
                    scale.into_iter().for_each(|scale| target.set_scale(scale));
                    position.into_iter().for_each(|(x, y)| target.set_position(x, y));
                }
            }
        }
        configuration.apply();
        self.flush();
    }

    pub fn power(&self, name: &str, on: bool) {
        let shared = self.shared.lock().expect("outputs mutex poisoned");
        let switch = shared.panels.values().find(|panel| panel.name == name).and_then(|panel| panel.switch.as_ref());
        if let Some(switch) = switch {
            switch.set_mode(if on { zwlr_output_power_v1::Mode::On } else { zwlr_output_power_v1::Mode::Off });
        }
        self.flush();
    }

    fn flush(&self) {
        if let Err(err) = self.connection.flush() {
            error!("failed to send screen settings: {err}");
        }
    }
}

/// Dispatch target.
struct Thread {
    shared: Arc<Mutex<Shared>>,
    switches: Option<ZwlrOutputPowerManagerV1>,
    messages: Sender<Message>,
    /// Head events arrived that no `done` closed yet.
    batch: bool,
    /// Something finished since the last [`Self::report`].
    changed: bool,
}

impl Thread {
    fn bind_output(&mut self, registry: &WlRegistry, global: u32, version: u32, qh: &QueueHandle<Self>) {
        let Some(switches) = &self.switches else { return };
        let output: WlOutput = registry.bind(global, version.min(4), qh, global);
        let switch = Some(switches.get_output_power(&output, qh, global));
        self.panels(|panels| drop(panels.insert(global, Panel { switch, ..Panel::default() })));
    }

    fn panels(&mut self, edit: impl FnOnce(&mut BTreeMap<u32, Panel>)) {
        edit(&mut self.shared.lock().expect("outputs mutex poisoned").panels);
        self.changed = true;
    }

    fn row(&mut self, proxy: &ZwlrOutputHeadV1, edit: impl FnOnce(&mut Row)) {
        self.batch = true;
        if let Some(row) =
            self.shared.lock().expect("outputs mutex poisoned").rows.iter_mut().find(|r| r.proxy == *proxy)
        {
            edit(row);
        }
    }

    /// Tells the engine what one round of events came to. Hyprland sends no `done` after a mode or
    /// scale change, so there an open batch only says to look.
    fn report(&mut self) {
        let event = if self.batch {
            Event::Stale
        } else if std::mem::take(&mut self.changed) {
            Event::Heads(self.shared.lock().expect("outputs mutex poisoned").heads())
        } else {
            return;
        };
        let _ = self.messages.send(Message::Event(event));
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Thread {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                state.bind_output(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.panels(|panels| {
                    if let Some(Panel { switch: Some(switch), .. }) = panels.remove(&name) {
                        switch.destroy();
                    }
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for Thread {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.panels(|panels| panels.entry(*global).or_default().name = name);
        }
    }
}

wayland_client::delegate_noop!(Thread: ZwlrOutputPowerManagerV1);
wayland_client::delegate_noop!(Thread: ZwlrOutputConfigurationHeadV1);

impl Dispatch<ZwlrOutputPowerV1, u32> for Thread {
    fn event(
        state: &mut Self,
        switch: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_power_v1::Event::Mode { mode: WEnum::Value(mode) } => {
                let on = Some(mode == zwlr_output_power_v1::Mode::On);
                state.panels(|panels| panels.entry(*global).or_default().on = on);
            }
            zwlr_output_power_v1::Event::Failed => {
                switch.destroy();
                state.panels(|panels| {
                    if let Some(panel) = panels.get_mut(global) {
                        (panel.switch, panel.on) = (None, None);
                    }
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Thread {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head: proxy } => {
                state.batch = true;
                let row = Row { proxy, head: Head::default(), modes: Vec::new(), current: None, position: None };
                state.shared.lock().expect("outputs mutex poisoned").rows.push(row);
            }
            zwlr_output_manager_v1::Event::Done { serial } => {
                state.shared.lock().expect("outputs mutex poisoned").serial = serial;
                (state.batch, state.changed) = (false, true);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Thread, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for Thread {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event;
        match event {
            Event::Name { name } => state.row(proxy, |row| row.head.name = name),
            Event::Description { description } => state.row(proxy, |row| row.head.description = description),
            Event::Make { make } => state.row(proxy, |row| row.head.make = make),
            Event::Model { model } => state.row(proxy, |row| row.head.model = model),
            Event::SerialNumber { serial_number } => state.row(proxy, |row| row.head.serial = serial_number),
            Event::Enabled { enabled } => state.row(proxy, |row| row.head.enabled = enabled != 0),
            Event::Scale { scale } => state.row(proxy, |row| row.head.scale = scale),
            Event::Mode { mode } => state.row(proxy, |row| {
                row.modes.push((mode, Mode { width: 0, height: 0, refresh: 0 }));
            }),
            Event::Position { x, y } => state.row(proxy, |row| row.position = Some((x, y))),
            Event::CurrentMode { mode } => state.row(proxy, |row| row.current = Some(mode)),
            Event::Finished => {
                state.batch = true;
                state.shared.lock().expect("outputs mutex poisoned").rows.retain(|row| row.proxy != *proxy);
                if proxy.version() >= 3 {
                    proxy.release();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(Thread, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for Thread {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.batch = true;
        let mut shared = state.shared.lock().expect("outputs mutex poisoned");
        if let zwlr_output_mode_v1::Event::Finished = event {
            shared.rows.iter_mut().for_each(|row| row.modes.retain(|(mode, _)| mode != proxy));
            drop(shared);
            if proxy.version() >= 3 {
                proxy.release();
            }
            return;
        }
        let Some((_, mode)) = shared.rows.iter_mut().flat_map(|row| &mut row.modes).find(|(mode, _)| mode == proxy)
        else {
            return;
        };
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                (mode.width, mode.height) = (width.max(0) as u32, height.max(0) as u32);
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => mode.refresh = refresh.max(0) as u32,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, u64> for Thread {
    fn event(
        state: &mut Self,
        configuration: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        ticket: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let outcome = match event {
            zwlr_output_configuration_v1::Event::Succeeded => Outcome::Handled,
            // Its serial was out of date: screens changed between the last `done` and `apply`.
            zwlr_output_configuration_v1::Event::Cancelled => Outcome::Stale,
            _ => Outcome::Refused,
        };
        let _ = state.messages.send(Message::Event(Event::Done(*ticket, outcome)));
        configuration.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blanked_screen_is_enabled_and_a_disabled_one_is_not() {
        let seen = |enabled, power| as_seen(Head { enabled, ..Head::default() }, power).enabled;
        assert!(seen(true, Some(true)) && seen(true, None) && seen(false, Some(false)));
        assert!(!seen(false, None) && !seen(false, Some(true)));
    }

    #[test]
    fn a_configuration_changes_only_what_was_asked_and_gives_a_lit_screen_a_mode() {
        let mode = |width| Mode { width, height: 1080, refresh: 60_000 };
        let wire = Head {
            name: "A".into(),
            enabled: true,
            modes: vec![mode(1920), mode(1280)],
            mode: Some(mode(1280)),
            ..Head::default()
        };
        let plan = |head: &Head, seen: bool, change| {
            head_plan(head, Some((1920, 0)), &[Head { enabled: seen, ..head.clone() }], &[("A".to_string(), change)])
        };
        let nothing = Change::default();
        assert_eq!(plan(&wire, true, nothing), Some(Plan::default()));
        assert_eq!(plan(&wire, true, Change { enabled: Some(false), ..nothing }), None);
        let both = Change { mode: Some(mode(1920)), scale: Some(2.0), enabled: None };
        assert_eq!(plan(&wire, true, both), Some(Plan { mode: both.mode, scale: both.scale, position: None }));
        let off = Head { enabled: false, ..wire };
        assert_eq!(plan(&off, false, nothing), None, "off and left alone");
        let lit = |width| Some(Plan { mode: Some(mode(width)), scale: None, position: Some((1920, 0)) });
        assert_eq!(plan(&off, true, nothing), lit(1280), "blanked, so it is configured lit, where it was");
        let on = Change { enabled: Some(true), ..nothing };
        assert_eq!(plan(&Head { mode: None, ..off }, false, on), lit(1920));
        assert_eq!(head_plan(&Head::default(), None, &[], &[("A".to_string(), on)]), None, "another screen's change");
    }
}
