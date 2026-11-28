//! `window` (`xdg_toplevel`): creation, size negotiation and live property updates.

use shared::{debug, error, warn};

use smithay_client_toolkit::reexports::csd_frame::WindowManagerCapabilities;
use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;

use super::*;
use crate::layout::node::{Decorations, EdgeInsets};
use crate::lua::call_logged;
use crate::lua::toplevel::{Action, Bounds, Capabilities, Edge, Request, Tiled, ToplevelState};
use crate::wayland::surface::MapState;
use crate::wayland::surface::TrackedRole;

/// Fallback for a compositor-selected window axis without `min_size`. ponytail: fixed 640x480;
/// with no min size, that is the opening size when the first configure leaves an axis zero.
/// Upgrade: an advisory initial size property, or solver-backed `Content` sizing (ADR-0077).
const UNCONFIGURED_WINDOW_SIZE: (f32, f32) = (640.0, 480.0);
/// Window geometry size (the buffer less `geometry_inset`): a configured axis wins, else
/// `min_size`, else 640x480, clamped by a positive `max_size` and to at least 1.
fn toplevel_size_for(
    new_size: (Option<std::num::NonZeroU32>, Option<std::num::NonZeroU32>),
    spec: &WindowSpec,
) -> (u32, u32) {
    let axis = |configured: Option<std::num::NonZeroU32>, fallback: f32, min: f32, max: f32| -> u32 {
        if let Some(configured) = configured {
            return configured.get();
        }
        let mut picked = if min > 0.0 { min } else { fallback };
        if max > 0.0 {
            picked = picked.min(max);
        }
        picked.max(1.0) as u32
    };
    let min = spec.min_size.unwrap_or(SizeHint { width: 0.0, height: 0.0 });
    let max = spec.max_size.unwrap_or(SizeHint { width: 0.0, height: 0.0 });
    (
        axis(new_size.0, UNCONFIGURED_WINDOW_SIZE.0, min.width, max.width),
        axis(new_size.1, UNCONFIGURED_WINDOW_SIZE.1, min.height, max.height),
    )
}
/// The buffer size around a `geometry`-sized window and its `set_window_geometry` rect (x, y,
/// width, height). Whole logical px, because both the surface size and the request are integers.
pub(super) fn window_frame(geometry: (u32, u32), inset: EdgeInsets) -> ((u32, u32), [u32; 4]) {
    let [top, right, bottom, left] = [inset.top, inset.right, inset.bottom, inset.left].map(|n| n.round() as u32);
    ((geometry.0 + left + right, geometry.1 + top + bottom), [left, top, geometry.0, geometry.1])
}
/// Live `xdg_toplevel` changes (ADR-0049 amendment). All protocol fields are diffed because
/// title/app-id and size hints remain double-buffered after mapping; `id` is only reconcile
/// identity. `Option<Option<SizeHint>>` distinguishes unchanged from changed-to-absent, which
/// must reach `set_min_size(None)`/`set_max_size(None)` as protocol unset.
#[derive(Debug, Default, PartialEq)]
struct WindowUpdate {
    title: Option<String>,
    app_id: Option<String>,
    min_size: Option<Option<SizeHint>>,
    max_size: Option<Option<SizeHint>>,
    decorations: Option<Decorations>,
    geometry_inset: Option<EdgeInsets>,
}
fn window_update(applied: &WindowSpec, fresh: &WindowSpec) -> WindowUpdate {
    WindowUpdate {
        geometry_inset: (fresh.geometry_inset != applied.geometry_inset).then_some(fresh.geometry_inset),
        title: (fresh.title != applied.title).then(|| fresh.title.clone()),
        app_id: (fresh.app_id != applied.app_id).then(|| fresh.app_id.clone()),
        min_size: (fresh.min_size != applied.min_size).then_some(fresh.min_size),
        max_size: (fresh.max_size != applied.max_size).then_some(fresh.max_size),
        decorations: (fresh.decorations != applied.decorations).then_some(fresh.decorations),
    }
}

impl From<Decorations> for DecorationMode {
    fn from(decorations: Decorations) -> Self {
        match decorations {
            Decorations::Server => Self::Server,
            Decorations::Client => Self::Client,
        }
    }
}

/// Anything the compositor does not name server-side is drawn by the client.
impl From<DecorationMode> for Decorations {
    fn from(mode: DecorationMode) -> Self {
        match mode {
            DecorationMode::Server => Self::Server,
            _ => Self::Client,
        }
    }
}

/// The `toplevel(id):state()` value for one configure: the compositor's state flags, bounds,
/// capabilities and the decoration mode it chose.
fn toplevel_state(configure: &WindowConfigure) -> ToplevelState {
    let caps = configure.capabilities;
    ToplevelState {
        activated: configure.is_activated(),
        maximized: configure.is_maximized(),
        fullscreen: configure.is_fullscreen(),
        resizing: configure.is_resizing(),
        tiled: Tiled {
            left: configure.is_tiled_left(),
            right: configure.is_tiled_right(),
            top: configure.is_tiled_top(),
            bottom: configure.is_tiled_bottom(),
        },
        bounds: configure.suggested_bounds.map(|(width, height)| Bounds { width, height }),
        capabilities: Capabilities {
            window_menu: caps.contains(WindowManagerCapabilities::WINDOW_MENU),
            maximize: caps.contains(WindowManagerCapabilities::MAXIMIZE),
            fullscreen: caps.contains(WindowManagerCapabilities::FULLSCREEN),
            minimize: caps.contains(WindowManagerCapabilities::MINIMIZE),
        },
        decoration: configure.decoration_mode.into(),
    }
}
/// A [`SizeHint`] in protocol units; `None` remains unset, sent as protocol zero.
fn size_hint_pair(hint: Option<SizeHint>) -> Option<(u32, u32)> {
    hint.map(|hint| (hint.width.max(0.0) as u32, hint.height.max(0.0) as u32))
}

/// The press serial `window`'s frame request may carry, or why it may not: compositors check the
/// serial against the press that started the grab, so one armed on another surface is refused.
fn frame_serial(shown: bool, armed: Option<&ArmedSerial>, window: &str) -> Result<u32, &'static str> {
    match armed {
        _ if !shown => Err("names no shown window"),
        Some(armed) if armed.instance_id == window => Ok(armed.serial),
        Some(_) => Err("is not the surface that was pressed"),
        None => Err("has no press serial armed"),
    }
}

fn resize_edge(edge: Edge) -> ResizeEdge {
    match edge {
        Edge::Top => ResizeEdge::Top,
        Edge::Bottom => ResizeEdge::Bottom,
        Edge::Left => ResizeEdge::Left,
        Edge::Right => ResizeEdge::Right,
        Edge::TopLeft => ResizeEdge::TopLeft,
        Edge::TopRight => ResizeEdge::TopRight,
        Edge::BottomLeft => ResizeEdge::BottomLeft,
        Edge::BottomRight => ResizeEdge::BottomRight,
    }
}

impl App {
    /// Sends the `toplevel(id)` requests the press-time callbacks queued, with this press's serial
    /// (ADR-0049 amendment). Returns whether the compositor took the pointer, so the caller drops
    /// the press state it will never see released. A refused request warns and sends nothing.
    pub(in crate::wayland) fn send_toplevel_requests(&mut self) -> bool {
        let mut sent = false;
        for Request { window: id, action } in crate::lua::toplevel::end_press(self.client.lua()) {
            let window = self.surfaces.iter().find_map(|tracked| match &tracked.role {
                TrackedRole::Window { window: Some(window), .. } if tracked.surface_id == id => Some(window),
                _ => None,
            });
            let serial = frame_serial(window.is_some(), self.input_serial.as_ref(), &id);
            let (Some(window), Ok(serial), Some(seat)) = (window, &serial, self.pointer_seat()) else {
                let why = serial.err().unwrap_or("has no seat");
                warn!("toplevel({id:?}): {why}, so the frame request was not sent");
                continue;
            };
            match action {
                Action::Move => window.move_(&seat, *serial),
                Action::Resize(edge) => window.resize(&seat, *serial, resize_edge(edge)),
                Action::Menu(at) => window.show_window_menu(&seat, *serial, at),
                _ => continue, // `end_press` hands over only serial-bound requests
            }
            sent = true;
        }
        sent
    }

    /// Sends the maximize, minimize and fullscreen requests queued since the last turn. They need no
    /// serial, but a window without its first configure is skipped. The result arrives by configure.
    pub(in crate::wayland) fn send_toplevel_state_requests(&mut self) {
        for Request { window: id, action } in crate::lua::toplevel::take_state_requests(self.client.lua()) {
            let window = self.surfaces.iter().find_map(|tracked| match &tracked.role {
                TrackedRole::Window { window: Some(window), .. }
                    if tracked.surface_id == id && tracked.map_state == MapState::Mapped =>
                {
                    Some(window)
                }
                _ => None,
            });
            let Some(window) = window else {
                debug!("toplevel({id:?}): names no configured window, so {action:?} was not sent");
                continue;
            };
            match action {
                Action::Maximize(true) => window.set_maximized(),
                Action::Maximize(false) => window.unset_maximized(),
                Action::Minimize => window.set_minimized(),
                Action::Fullscreen(true) => window.set_fullscreen(None),
                Action::Fullscreen(false) => window.unset_fullscreen(),
                Action::Move | Action::Resize(_) | Action::Menu(_) => {}
            }
        }
    }

    /// [`App::create_surfaces`]'s `window` arm: always track it, but create `xdg_toplevel` only
    /// when visible (ADR-0049 decision 1). The entry lets later re-resolves observe `visible`.
    pub(in crate::wayland) fn create_window(
        &mut self,
        qh: &QueueHandle<App>,
        spec: &WindowSpec,
        instance: &SurfaceInstance,
        visible: bool,
    ) {
        self.surfaces.push(TrackedSurface::new(
            TrackedRole::Window { window: None, spec: spec.clone(), geometry: (0, 0), refusal_logged: false },
            instance.instance_id.clone(),
        ));
        if visible {
            let index = self.surfaces.len() - 1;
            self.show_window(qh, index);
        }
    }

    /// Diff a fresh `window` spec and send changed fields. Hidden windows have no object to
    /// update, but retain the latest spec so a title changed three times while closed opens with
    /// the third value (ADR-0049 decision 1).
    pub(in crate::wayland) fn apply_window_change(&mut self, index: usize, fresh: WindowSpec) {
        let TrackedRole::Window { window, spec: applied, .. } = &mut self.surfaces[index].role else {
            return;
        };
        let update = window_update(applied, &fresh);
        *applied = fresh;
        let Some(window) = window.as_ref() else {
            return;
        };
        if let Some(title) = update.title {
            window.set_title(title);
        }
        if let Some(app_id) = update.app_id {
            window.set_app_id(app_id);
        }
        // Minimum before maximum avoids a transient inverted pair and `invalid_size`; the parser
        // already rejects the final pairing.
        if let Some(min_size) = update.min_size {
            window.set_min_size(size_hint_pair(min_size));
        }
        if let Some(max_size) = update.max_size {
            window.set_max_size(size_hint_pair(max_size));
        }
        if let Some(decorations) = update.decorations {
            window.request_decoration_mode(Some(decorations.into()));
        }
        // No configure follows an inset change; before the first one there is no geometry to frame.
        if update.geometry_inset.is_some()
            && self.surfaces[index].map_state == MapState::Mapped
            && let Some(buffer) = self.frame_window(index)
        {
            self.set_surface_size(index, buffer);
        }
    }

    /// Stages `set_window_geometry` for the last configured geometry inside a buffer grown by
    /// `geometry_inset`, committed by the paint that attaches that buffer; returns its size.
    fn frame_window(&self, index: usize) -> Option<(u32, u32)> {
        let TrackedRole::Window { window: Some(window), spec, geometry, .. } = &self.surfaces[index].role else {
            return None;
        };
        let (buffer, [x, y, width, height]) = window_frame(*geometry, spec.geometry_inset);
        window.set_window_geometry(x, y, width, height);
        Some(buffer)
    }

    /// Creates the toplevel and its required initial unbuffered commit (ADR-0040 decisions
    /// 4-5, ADR-0049 decision 1), then waits in `AwaitingConfigure`. SCTK acks configure before
    /// the handler. `XdgShell::bind` already picked up `zxdg_decoration_manager_v1` with
    /// `xdg_wm_base`, so `WindowDecorations::RequestServer` plus
    /// [`Window::request_decoration_mode`] is the whole decoration path, with no second global.
    /// The window geometry waits for the first configure ([`App::frame_window`]). Missing
    /// xdg-shell logs once per visible run and leaves the window absent, not fatal.
    pub(in crate::wayland) fn show_window(&mut self, qh: &QueueHandle<App>, index: usize) {
        let Some(xdg_shell) = self.xdg_shell.as_ref() else {
            if missing_xdg_is_new(&mut self.surfaces[index].role) {
                error!(
                    "{}: this compositor advertises no xdg_wm_base, so no window can be created for it",
                    self.surfaces[index].surface_id
                );
            }
            return;
        };
        let TrackedRole::Window { spec, .. } = &self.surfaces[index].role else {
            return;
        };
        let spec = spec.clone();

        let surface = self.compositor_state.create_surface(qh);
        let scale = self.surface_scale(&surface, qh);
        let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, qh);
        // The constructor decides whether the decoration object exists; this sets its mode.
        // The compositor's answer is accepted and published through `toplevel(id):state()`.
        window.request_decoration_mode(Some(spec.decorations.into()));
        window.set_title(spec.title.clone());
        window.set_app_id(spec.app_id.clone());
        // Hints do not clamp layout, but bound the size chosen for `None` configure axes.
        window.set_min_size(size_hint_pair(spec.min_size));
        window.set_max_size(size_hint_pair(spec.max_size));
        // Required initial commit without a buffer; configure then permits attachment.
        window.commit();

        if let TrackedRole::Window { window: slot, .. } = &mut self.surfaces[index].role {
            *slot = Some(window);
        }
        self.surfaces[index].scale = scale;
        self.surfaces[index].map_state = MapState::AwaitingConfigure;
        debug!("{} creating: visible = true", self.surfaces[index].surface_id);
    }
}

/// Whether this visible run has not yet logged missing `xdg_wm_base`.
fn missing_xdg_is_new(role: &mut TrackedRole) -> bool {
    let TrackedRole::Window { refusal_logged, .. } = role else {
        return false;
    };
    !std::mem::replace(refusal_logged, true)
}

/// `xdg_toplevel` handler for `window`.
impl WindowHandler for App {
    /// `xdg_toplevel::close` is a request, not a command: config may ignore it. Do not destroy
    /// here; doing so would leave `visible=true` describing a missing window and the next resolve
    /// would create a second one (ADR-0049 decision 2). Clone the callback before Lua; log and
    /// swallow raises like `fire_on_click`.
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, window: &Window) {
        let Some(index) = self.index_of_surface(window.wl_surface()) else {
            return;
        };
        let surface_id = self.surfaces[index].surface_id.clone();
        let on_close_request = self.client.scene().surface(&surface_id).and_then(|tree| {
            crate::layout::node::fields::window::on_close_request.read(&tree.properties).ok().flatten()
        });
        let Some(on_close_request) = on_close_request else {
            debug!(
                2; "{surface_id}: the compositor asked it to close and no `on_close_request` declined or accepted; staying open"
            );
            return;
        };
        call_logged(&on_close_request, (), format_args!("{surface_id}: on_close_request"));
    }

    /// SCTK has acked this configure. `new_size` may leave axes to the client; no frame is drawn
    /// for client-side decoration (ADR-0040 decision 4). The rest of the configure is published to
    /// `toplevel(id):state()`; the main loop's pass re-resolves its readers the same turn.
    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let Some(index) = self.index_of_surface(window.wl_surface()) else {
            return;
        };
        let surface_id = self.surfaces[index].surface_id.clone();
        crate::lua::toplevel::publish(self.client.lua(), &surface_id, toplevel_state(&configure));
        let first = self.surfaces[index].map_state == MapState::AwaitingConfigure;
        let TrackedRole::Window { spec, geometry, .. } = &mut self.surfaces[index].role else {
            return;
        };
        let size = toplevel_size_for(configure.new_size, spec);
        if !first && *geometry == size {
            return;
        }
        *geometry = size;
        if let Some(buffer) = self.frame_window(index) {
            self.set_surface_size(index, buffer);
            self.map_on_configure(index);
            // An equal-size remap still needs its input region and other surface state applied.
            if first {
                self.client.mark_instance_dirty(&surface_id);
            }
            self.surfaces[index].mark_stale();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_window() -> WindowSpec {
        WindowSpec {
            id: "settings".to_string(),
            title: "Mantle settings".to_string(),
            app_id: "mantle.settings".to_string(),
            min_size: None,
            max_size: None,
            decorations: Default::default(),
            geometry_inset: Default::default(),
        }
    }

    fn nz(n: u32) -> Option<std::num::NonZeroU32> {
        std::num::NonZeroU32::new(n)
    }

    #[test]
    fn a_toplevel_axis_is_the_compositors_else_the_min_size_else_the_named_constant() {
        // A configured size binds and hints never override it; an unconfigured axis ("size as you wish") takes `min_size`.
        let hinted = WindowSpec {
            min_size: Some(SizeHint { width: 320.0, height: 240.0 }),
            max_size: Some(SizeHint { width: 1280.0, height: 800.0 }),
            ..settings_window()
        };
        let min_only = WindowSpec { max_size: None, ..hinted.clone() };
        for (configure, spec, expected, case) in [
            ((nz(1920), nz(1168)), &hinted, (1920, 1168), "a configured axis is taken as given"),
            ((None, None), &min_only, (320, 240), "unconfigured takes the min size"),
            ((nz(800), None), &min_only, (800, 240), "one axis each way"),
            ((None, None), &settings_window(), (640, 480), "no min size falls back to the constant"),
        ] {
            assert_eq!(toplevel_size_for(configure, spec), expected, "{case}");
        }
    }

    #[test]
    fn the_size_this_client_picks_stays_under_the_max_size_the_config_declared() {
        let mut spec = settings_window();
        spec.min_size = Some(SizeHint { width: 900.0, height: 900.0 });
        spec.max_size = Some(SizeHint { width: 400.0, height: 0.0 });
        // A zero `max_size` axis is not a maximum of zero: `set_max_size`'s own "0 means no
        // expected maximum size in the given dimension".
        assert_eq!(toplevel_size_for((None, None), &spec), (400, 900));
    }

    #[test]
    fn the_inset_grows_the_buffer_around_the_configured_geometry_and_never_the_geometry() {
        let inset = EdgeInsets { top: 10.0, right: 20.0, bottom: 30.0, left: 40.0 };
        // A maximized configure binds the geometry, so the shadow band is extra buffer.
        let mut spec = settings_window();
        spec.max_size = Some(SizeHint { width: 800.0, height: 600.0 });
        let geometry = toplevel_size_for((nz(1920), nz(1080)), &spec);
        assert_eq!(window_frame(geometry, inset), ((1980, 1120), [40, 10, 1920, 1080]));
        // The client-picked size and its hints are the geometry's, not the buffer's.
        spec.min_size = Some(SizeHint { width: 320.0, height: 240.0 });
        assert_eq!(window_frame(toplevel_size_for((None, None), &spec), inset), ((380, 280), [40, 10, 320, 240]));
        // Whole logical px: the surface size and `set_window_geometry` are integers.
        let fractional = EdgeInsets { top: 7.6, right: 7.4, bottom: 0.0, left: 0.5 };
        assert_eq!(window_frame((100, 100), fractional), ((108, 108), [1, 8, 100, 100]));
        assert_eq!(window_frame((100, 100), EdgeInsets::default()), ((100, 100), [0, 0, 100, 100]));
    }

    #[test]
    fn every_window_field_is_pushed_on_its_own_and_only_when_it_moved() {
        // All four, unlike a panel's diff: `xdg-shell.xml` allows `set_app_id`/`set_title` after
        // mapping, and both size hints are ordinary double-buffered requests, so a changed `title`
        // is an in-place update, not a recreate.
        let applied = settings_window();

        let mut renamed = applied.clone();
        renamed.title = "Settings".to_string();
        assert_eq!(
            window_update(&applied, &renamed),
            WindowUpdate { title: Some("Settings".to_string()), ..WindowUpdate::default() }
        );

        let mut rematched = applied.clone();
        rematched.app_id = "mantle.prefs".to_string();
        assert_eq!(
            window_update(&applied, &rematched),
            WindowUpdate { app_id: Some("mantle.prefs".to_string()), ..WindowUpdate::default() }
        );

        let mut bounded = applied.clone();
        bounded.min_size = Some(SizeHint { width: 320.0, height: 240.0 });
        assert_eq!(
            window_update(&applied, &bounded),
            WindowUpdate { min_size: Some(Some(SizeHint { width: 320.0, height: 240.0 })), ..WindowUpdate::default() }
        );

        let mut inset = applied.clone();
        inset.geometry_inset = EdgeInsets { top: 24.0, ..Default::default() };
        assert_eq!(
            window_update(&applied, &inset),
            WindowUpdate { geometry_inset: Some(inset.geometry_inset), ..WindowUpdate::default() }
        );

        let mut client_drawn = applied.clone();
        client_drawn.decorations = Decorations::Client;
        assert_eq!(
            window_update(&applied, &client_drawn),
            WindowUpdate { decorations: Some(Decorations::Client), ..WindowUpdate::default() }
        );
        assert_eq!(DecorationMode::from(Decorations::Client), DecorationMode::Client);
        assert_eq!(DecorationMode::from(Decorations::Server), DecorationMode::Server);

        assert_eq!(window_update(&applied, &applied.clone()), WindowUpdate::default(), "nothing moved, nothing sent");

        // The reason the size hint is `Option<Option<_>>`: dropping a `max_size` from a config has to
        // send the protocol's zero (unset) rather than leave the old maximum standing.
        let mut limited = settings_window();
        limited.max_size = Some(SizeHint { width: 1280.0, height: 800.0 });
        assert_eq!(
            window_update(&limited, &settings_window()),
            WindowUpdate { max_size: Some(None), ..WindowUpdate::default() }
        );
        assert_eq!(size_hint_pair(None), None, "which `Window::set_max_size` sends as the protocol's zero");
        assert_eq!(size_hint_pair(Some(SizeHint { width: 320.0, height: 240.0 })), Some((320, 240)));
    }

    #[test]
    fn a_configure_maps_to_the_state_a_config_reads() {
        use smithay_client_toolkit::reexports::csd_frame::WindowState;
        let mut configure = WindowConfigure::default();
        configure.state =
            WindowState::ACTIVATED | WindowState::MAXIMIZED | WindowState::TILED_LEFT | WindowState::TILED_TOP;
        configure.suggested_bounds = Some((1920, 1080));
        configure.capabilities = WindowManagerCapabilities::MAXIMIZE | WindowManagerCapabilities::MINIMIZE;
        configure.decoration_mode = DecorationMode::Server;
        assert_eq!(
            toplevel_state(&configure),
            ToplevelState {
                activated: true,
                maximized: true,
                fullscreen: false,
                resizing: false,
                tiled: Tiled { left: true, right: false, top: true, bottom: false },
                bounds: Some(Bounds { width: 1920, height: 1080 }),
                capabilities: Capabilities { window_menu: false, maximize: true, fullscreen: false, minimize: true },
                decoration: Decorations::Server,
            }
        );
        assert_eq!(
            toplevel_state(&WindowConfigure::default()),
            ToplevelState::default(),
            "no flags, all capabilities, client-drawn"
        );
    }

    #[test]
    fn window_configures_ack_and_queue_only_new_geometry() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(
            r#"return window { id = "win",
                title = toplevel("win"):state():map(function(s) return s.activated and "active" or "idle" end),
                child = rect { width = "fill", height = "fill" } }"#,
        );
        let window = |app: &App| match &app.surfaces[0].role {
            TrackedRole::Window { window: Some(window), .. } => window.clone(),
            _ => panic!("a shown window"),
        };
        let configure = |window: &Window, width: u32, serial: u32| {
            // xdg_toplevel.configure(width, height, states=[activated]), then xdg_surface.configure.
            let state = [width, 480, 4, 4].map(u32::to_ne_bytes).concat();
            let xdg = window.xdg_surface().id().protocol_id();
            mock.send(window.xdg_toplevel().id().protocol_id(), 0, &state);
            mock.send(xdg, 0, &serial.to_ne_bytes());
            (xdg, 4, serial)
        };
        let first = window(&app);
        let wl = first.wl_surface().id().protocol_id();
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(app.surfaces[0].map_state, MapState::AwaitingConfigure);
        assert_eq!(mock.commits_for(wl), 1, "the initial unbuffered commit");

        // Stand in for the first swap and its outstanding callback without requiring EGL.
        app.set_surface_size(0, (640, 480));
        app.map_on_configure(0);
        let TrackedRole::Window { geometry, .. } = &mut app.surfaces[0].role else { unreachable!() };
        *geometry = (640, 480);
        app.surfaces[0].frame_pending = true;
        let repeat_ack = configure(&first, 640, 1);
        queue.roundtrip(&mut app).unwrap();
        assert!(app.surfaces[0].frame_pending, "a repeated size keeps the pending callback");
        assert!(!app.has_stale_surfaces(), "a state-only configure owes no full repaint");
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        let TrackedRole::Window { spec, .. } = &app.surfaces[0].role else { unreachable!() };
        assert_eq!(spec.title, "active", "activation still reaches Lua readers");
        app.repaint_surfaces_named(&[&["win".into()]]);
        assert!(app.surfaces[0].paint_deferred, "state readers update on the pending frame");

        let resize_ack = configure(&first, 700, 2);
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(app.surfaces[0].configured_size, (700, 480));
        assert!(app.surfaces[0].frame_pending);
        assert!(app.has_stale_surfaces(), "a resize owes a new buffer");
        assert!(app.client.re_resolve_if_dirty());
        assert_eq!(app.client.scene().surface("win").unwrap().rect.width, 700.0);

        app.drop_role_object(0);
        app.show_window(&queue.handle(), 0);
        let reopened = window(&app);
        let remap_ack = configure(&reopened, 700, 3);
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(app.surfaces[0].map_state, MapState::Mapped);
        assert_eq!(app.surfaces[0].configured_size, (700, 480));
        assert!(!app.surfaces[0].frame_pending);
        assert!(app.has_stale_surfaces(), "a remap at the old size still owes its first buffer");
        assert!(app.egl.is_none() && !app.exit, "configure dispatch never paints");
        queue.roundtrip(&mut app).unwrap();
        let requests = mock.requests.lock().unwrap();
        for ack in [repeat_ack, resize_ack, remap_ack] {
            assert!(requests.contains(&ack), "SCTK acks each configure");
        }
    }

    fn armed(on: &str) -> ArmedSerial {
        ArmedSerial { serial: 7, instance_id: on.into() }
    }

    #[test]
    fn a_frame_request_needs_a_shown_window_and_its_own_press_serial() {
        assert_eq!(frame_serial(true, Some(&armed("main")), "main"), Ok(7));
        assert!(frame_serial(false, Some(&armed("main")), "main").is_err(), "hidden or unknown window");
        assert!(frame_serial(true, Some(&armed("other")), "main").is_err(), "another surface's press");
        assert!(frame_serial(true, None, "main").is_err(), "no armed serial");
    }

    #[test]
    fn missing_xdg_refusal_throttles_repeats_and_resets_when_hidden() {
        let mut role =
            TrackedRole::Window { window: None, spec: settings_window(), geometry: (0, 0), refusal_logged: false };
        assert!(missing_xdg_is_new(&mut role), "first missing-xdg refusal logs");
        assert!(!missing_xdg_is_new(&mut role), "repeated refusal in the same visible run is suppressed");

        let (mut app, _dir) = App::test_app(
            r#"
            show = state("show", false)
            return window { id = "settings", visible = show }
            "#,
        );
        app.xdg_shell = None;
        app.client.lua().load("show:set(true)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        let is_logged =
            |app: &App| matches!(app.surfaces[0].role, TrackedRole::Window { window: None, refusal_logged: true, .. });
        assert!(is_logged(&app), "startup show_window records the missing-xdg refusal");
        assert_eq!(app.surfaces[0].map_state, MapState::Unmapped, "retry remains open without xdg_wm_base");

        app.apply_resolved_surface_state();
        assert!(!missing_xdg_is_new(&mut app.surfaces[0].role), "a later pass while still visible stays suppressed");

        app.client.lua().load("show:set(false)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        assert!(
            matches!(app.surfaces[0].role, TrackedRole::Window { refusal_logged: false, .. }),
            "resolving visible = false clears the logged refusal"
        );

        app.client.lua().load("show:set(true)").exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        assert!(is_logged(&app), "a new visible run logs once again");
        assert_eq!(app.surfaces[0].map_state, MapState::Unmapped);
    }

    #[test]
    fn a_live_title_with_a_nul_reads_the_default_and_keeps_the_window() {
        let (mut app, _dir, _queue, _mock) = App::test_app_with_wire(
            r#"
            title = state("title", "ok")
            return window { id = "w", title = title }
            "#,
        );
        let title = |app: &App| match &app.surfaces[0].role {
            TrackedRole::Window { spec, window, .. } => (spec.title.clone(), window.is_some()),
            _ => panic!("a window"),
        };
        app.apply_resolved_surface_state();
        assert_eq!(title(&app), ("ok".to_string(), true));
        app.client.lua().load(r#"title:set("a\0b")"#).exec().unwrap();
        assert!(app.client.re_resolve_if_dirty());
        app.apply_resolved_surface_state();
        assert_eq!(app.surfaces.len(), 1);
        assert_eq!(title(&app), (String::new(), true), "a refused live value reads the default, as for any property");
    }
}
