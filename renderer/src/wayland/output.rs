//! Connected outputs (`wl_output`), the `screens` payload, and presentation feedback.
//! `Screen`/`OutputFacts` feed both the Lua signal and `layout::instance` monitor matching
//! (ADR-0041 decision 2).

use super::*;
use crate::wayland::surface::TrackedRole;
use shared::{debug, info, warn};

/// One connected output, the source for the `screens` signal and `output` matching
/// (ADR-0041 decision 2).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Screen {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: i32,
    fractional_scale: f64,
    /// Hz; `wl_output::mode` reports millihertz, so conversion happens once here.
    refresh: f64,
    orientation: &'static str,
    model: String,
    description: Option<String>,
}
/// The `OutputInfo` fields [`screen_entry`] reads, copied by [`App::screens`] because SCTK's type
/// is `#[non_exhaustive]` and has no public constructor for unit tests.
struct OutputFacts {
    name: Option<String>,
    /// `logical_position` (`xdg_output`), else the `wl_output` geometry `location`.
    position: (i32, i32),
    logical_size: Option<(i32, i32)>,
    /// The current `Mode`'s `(dimensions, refresh_rate)`, or `None`; the pair stays coherent.
    current_mode: Option<((i32, i32), i32)>,
    scale_factor: i32,
    /// `wl_output::geometry`'s transform.
    transform: wl_output::Transform,
    model: String,
    description: Option<String>,
}
/// Floor under [`texture_budget`] for a small display, or one whose size no output has reported yet
/// (ADR-0123).
const MIN_TEXTURE_BUDGET: usize = 16 << 20;

/// The `ImageCache` idle-texture budget for this machine's displays (ADR-0182): one screenful of
/// RGBA per output, floored at [`MIN_TEXTURE_BUDGET`].
///
/// Idle is the operative word: `trim` charges only textures no mapped surface shows, and a
/// `Fit::Cover` raster wallpaper is cropped to one screenful, so an output's ceiling is two screenfuls.
///
/// Every texture is sized by the box it is drawn into, except a tile's, at most 16 MiB, and a
/// covering SVG's, which is stored whole: up to four boxes for a very long picture.
///
/// One screenful per output is the largest single image a shell draws, times the number of places
/// it can draw one, which is what a config changing every wallpaper at once asks for. Physical
/// pixels, not logical: that is what `ImageCache` keys on.
pub(super) fn texture_budget(screens: &[Screen]) -> usize {
    let screenful = |screen: &Screen| {
        let scale = screen.scale.max(1) as usize;
        let (width, height) = (screen.width.max(0) as usize, screen.height.max(0) as usize);
        width.saturating_mul(scale).saturating_mul(height.saturating_mul(scale)).saturating_mul(4)
    };
    screens.iter().map(screenful).sum::<usize>().max(MIN_TEXTURE_BUDGET)
}

/// The id surfaces and `screens` know an output by: its compositor name, or its position below
/// `wl_output` v4 (see [`screen_entry`]).
pub(super) fn output_name(index: usize, name: Option<&str>) -> String {
    name.map_or_else(|| format!("output-{index}"), str::to_owned)
}

/// One `screens` entry, or `None` if size is unknown. Prefer `logical_size` (`xdg_output`/
/// `wl_output` v4 compositor space), then the current `Mode` dimensions; never invent a size.
/// ponytail: below `wl_output` v4 ids are positional `"output-{index}"`; only a compositor name fixes it.
fn screen_entry(index: usize, facts: &OutputFacts) -> Option<Screen> {
    let (width, height) = facts.logical_size.or_else(|| facts.current_mode.map(|(dimensions, _)| dimensions))?;
    Some(Screen {
        name: output_name(index, facts.name.as_deref()),
        x: facts.position.0,
        y: facts.position.1,
        width,
        height,
        scale: facts.scale_factor,
        fractional_scale: fractional_scale(facts),
        // `Mode` allows zero when an output has no correct refresh rate, such as a virtual output.
        refresh: facts.current_mode.map_or(0.0, |(_, rate)| f64::from(rate) / 1000.0),
        orientation: orientation_str(facts.transform),
        model: facts.model.clone(),
        description: facts.description.clone(),
    })
}

/// Falls back to the integer scale without a mode or a logical size.
fn fractional_scale(facts: &OutputFacts) -> f64 {
    let fallback = f64::from(facts.scale_factor);
    let (Some(((mode_width, mode_height), _)), Some((logical_width, _))) = (facts.current_mode, facts.logical_size)
    else {
        return fallback;
    };
    if logical_width == 0 {
        return fallback;
    }
    // A mode is measured before rotation; a logical size after it.
    f64::from(if crate::image::capture::quarter_turn(facts.transform) { mode_height } else { mode_width })
        / f64::from(logical_width)
}

fn orientation_str(transform: wl_output::Transform) -> &'static str {
    use wl_output::Transform;
    match transform {
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped_90",
        Transform::Flipped180 => "flipped_180",
        Transform::Flipped270 => "flipped_270",
        _ => "normal",
    }
}

/// Per-output fields as a JSON array, pushed through the same `json::to_lua` as
/// capability `StateSnapshot`s (ADR-0041 decision 2).
pub(super) fn screens_payload(screens: &[Screen]) -> serde_json::Value {
    serde_json::Value::Array(
        screens
            .iter()
            .map(|screen| {
                serde_json::json!({
                    "name": screen.name,
                    "x": screen.x,
                    "y": screen.y,
                    "width": screen.width,
                    "height": screen.height,
                    "scale": screen.scale,
                    "fractional_scale": screen.fractional_scale,
                    "refresh": screen.refresh,
                    "orientation": screen.orientation,
                    "model": screen.model,
                    "description": screen.description,
                })
            })
            .collect(),
    )
}

/// The `screens` payload `mantle check` evaluates with: the one output it lays out on.
pub(crate) fn check_screens(name: &str, size: layout::LogicalSize) -> serde_json::Value {
    screens_payload(&[Screen {
        name: name.to_owned(),
        x: 0,
        y: 0,
        width: size.width as i32,
        height: size.height as i32,
        scale: 1,
        fractional_scale: 1.0,
        refresh: 60.0,
        orientation: "normal",
        model: "sample".to_owned(),
        description: Some("sample".to_owned()),
    }])
}

/// The same names and sizes `layout::instance` uses for `output` matching and `available`.
pub(super) fn geometries_from(screens: &[Screen]) -> Vec<OutputGeometry> {
    screens
        .iter()
        .map(|screen| OutputGeometry {
            name: screen.name.clone(),
            size: layout::LogicalSize { width: screen.width as f32, height: screen.height as f32 },
        })
        .collect()
}

impl App {
    /// The output named `name`, resolved like `panel.output` (ADR-0246).
    pub(super) fn wl_output_named(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.output_state.outputs().enumerate().find_map(|(index, output)| {
            let info = self.output_state.info(&output)?;
            (output_name(index, info.name.as_deref()) == name).then_some(output)
        })
    }

    /// Every connected output as [`Screen`]. A departing output is excluded because SCTK calls
    /// `output_destroyed` before removing it from `OutputState`, so `outputs()` still lists it.
    pub(super) fn screens(&self, departing: Option<&wl_output::WlOutput>) -> Vec<Screen> {
        let mut screens = Vec::new();
        for (index, output) in self.output_state.outputs().enumerate() {
            if departing == Some(&output) {
                continue;
            }
            let Some(info) = self.output_state.info(&output) else {
                debug!("output {index} advertised no info yet; no surface created on it");
                continue;
            };
            let facts = OutputFacts {
                name: info.name.clone(),
                position: info.logical_position.unwrap_or(info.location),
                logical_size: info.logical_size,
                current_mode: info
                    .modes
                    .iter()
                    .find(|mode| mode.current)
                    .map(|mode| (mode.dimensions, mode.refresh_rate)),
                scale_factor: info.scale_factor,
                transform: info.transform,
                model: info.model.clone(),
                description: info.description.clone(),
            };
            match screen_entry(index, &facts) {
                Some(screen) => screens.push(screen),
                None => debug!(
                    "output {:?} reports neither a logical size nor a current mode; no surface created on it",
                    info.name.as_deref().unwrap_or("<unnamed>")
                ),
            }
        }
        screens
    }

    /// Handles an output appearing, changing, or leaving: update `screens` only when its payload
    /// changed. `update_output` also fires for things `screens` does not carry; re-running the
    /// rest for one would re-evaluate for nothing. Reconcile `output = "all"`
    /// instances in place (ADR-0038 decision 3), then re-evaluate, which catches a config's `screens`
    /// loop changing surface ids (ADR-0041 decisions 2-3).
    fn handle_output_change(&mut self, qh: &QueueHandle<App>, departing: Option<&wl_output::WlOutput>) {
        // Before the early return: a panel refused under the old outputs may fit the new ones.
        self.output_epoch += 1;
        if self.surfaces.iter().any(|s| matches!(s.role, TrackedRole::Panel { refused: true, .. })) {
            self.client.mark_dirty();
        }
        let screens = self.screens(departing);
        // Before the early return: an output arriving during the startup burst changes what the
        // cache may hold even though nothing else here runs yet.
        self.image_cache.set_texture_budget(texture_budget(&screens));
        self.captures.clear_failures();
        if !self.client.set_screens(screens_payload(&screens)) || !self.startup_complete {
            // Seed from the initial output burst; `startup_complete` gates the rest.
            return;
        }
        self.finish_reload();
        info!("outputs changed: {:?}", screens.iter().map(|s| s.name.as_str()).collect::<Vec<_>>());

        let specs = self.client.applied_surface_specs();
        let fresh = expand_instances(&specs, &geometries_from(&screens));
        let reconcile = reconcile_instances(self.client.instances(), &fresh, &[]);

        for instance_id in &reconcile.removed {
            self.destroy_surface_by_id(instance_id);
        }
        // Percent resolves against the output's logical size, not the compositor-configured panel
        // size. Windows have no output size.
        for instance in &fresh {
            if let Some(TrackedRole::Panel { output_size, .. }) =
                self.surfaces.iter_mut().find(|s| s.surface_id == instance.instance_id).map(|s| &mut s.role)
            {
                *output_size = instance.available;
            }
        }
        // Before `create_surfaces`, which reads the scene for a new surface's `visible`.
        self.client.set_instances(reconcile.instances);
        // For when `shell.lua` fails below: only a pass gives the added instances their trees.
        self.client.mark_dirty();
        self.create_surfaces(qh, &specs, &reconcile.added);
        if self.client.reevaluate() {
            self.apply_pending(qh, departing);
        }
    }

    /// Applies a successful re-evaluation (ADR-0216). The fresh instances reach the scene before
    /// the apply, which refuses an instance of a removed declaration; protocol objects change only
    /// once it succeeds, and an unchanged surface set reconciles to no change.
    ///
    /// `departing` is still in SCTK's list; expanding against it re-creates its instances.
    pub(super) fn apply_pending(&mut self, qh: &QueueHandle<App>, departing: Option<&wl_output::WlOutput>) {
        self.finish_reload();
        let Some((specs, rebuilt)) = self.client.pending_surfaces() else {
            return;
        };
        // A renamed lock's new surface lands on an output niri still counts as locked:
        // `duplicate_output`, killing the connection under the held lock. Removal is vetoed by the apply.
        let renames_lock = specs.iter().any(|spec| {
            matches!(spec, crate::layout::node::SurfaceSpec::Lock(_))
                && rebuilt.iter().any(|id| id == spec.declared_id())
        });
        if renames_lock && self.session_lock.is_some() {
            const RENAMES_LOCK: &str =
                "this reload renames the lock surface; refused while locked, save again after unlock";
            warn!("{RENAMES_LOCK}");
            self.client.set_rescue_state(true, RENAMES_LOCK);
            self.client.discard_pending();
            return;
        }
        let outputs = geometries_from(&self.screens(departing));
        warn_unmatched_outputs(&specs, &outputs);
        let fresh = expand_instances(&specs, &outputs);
        let reconcile = reconcile_instances(self.client.instances(), &fresh, &rebuilt);
        let previous = self.client.instances().to_vec();
        self.client.set_instances(reconcile.instances);
        if !self.client.handle_apply_pending() {
            self.client.set_instances(previous);
            return;
        }
        // Icons may resolve to other files under unchanged display lists.
        crate::image::icons::reload(crate::lua::icon_theme::declared(self.client.lua()));
        self.client.send_outputs_file();
        self.mark_surfaces_stale_where(crate::layout::paint::DisplayList::draws_an_icon);
        // The replaced evaluation's tables are garbage now.
        self.trim.request(std::time::Instant::now());
        let mut removals = Vec::new();
        for instance_id in &reconcile.removed {
            if reconcile.added.iter().any(|added| &added.instance_id == instance_id) {
                // Same id: keep the tree the apply just built.
                self.untrack_surface(instance_id);
            } else {
                removals.push(instance_id.clone());
            }
        }
        self.reload_removals = Some(removals);
        self.create_surfaces(qh, &specs, &reconcile.added);
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if let Some(index) = self.index_of_surface(surface)
            && !self.surfaces[index].scale.fractional()
            && surface.version() >= 3
            && new_factor > 0
            && self.surfaces[index].scale.set_integer(new_factor)
        {
            self.surfaces[index].mark_stale();
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    /// A frame callback `App::paint_surface` requested for animation or an immediate image retry
    /// (ADR-0145). Only this surface ticks: another output's callback would otherwise advance and
    /// repaint it faster than its own output refreshes.
    fn frame(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _time: u32) {
        let Some(index) = self.index_of_surface(surface) else { return };
        let tracked = &mut self.surfaces[index];
        tracked.frame_pending = false;
        if !tracked.frame_ticks {
            tracked.paint_deferred = true;
            return;
        }
        if !self.animation_frames_due.contains(&tracked.surface_id) {
            self.animation_frames_due.push(tracked.surface_id.clone());
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    // Update `screens`, then ask for a re-evaluation (ADR-0041 decisions 2 and 4).
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.handle_output_change(qh, None);
    }

    // SCTK also routes an output's first `xdg_output` here, not to `new_output`.
    fn update_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: wl_output::WlOutput) {
        self.handle_output_change(qh, None);
    }

    fn output_destroyed(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        // `remove_global` calls this before removing the output from SCTK's `OutputState`.
        self.handle_output_change(qh, Some(&output));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(name: Option<&str>) -> OutputFacts {
        OutputFacts {
            name: name.map(str::to_string),
            position: (0, 0),
            logical_size: Some((1920, 1080)),
            current_mode: Some(((1920, 1080), 60_000)),
            scale_factor: 1,
            transform: wl_output::Transform::Normal,
            model: "TEST".to_string(),
            description: None,
        }
    }

    #[test]
    fn a_screens_size_comes_from_the_logical_size_then_the_current_mode_then_nowhere() {
        // Layer geometry is in logical space, so the raw mode would be the wrong grid at scale 2; with neither there is no screen.
        for (logical, mode, scale, expected, case) in [
            (Some((1920, 1080)), Some(((3840, 2160), 60_000)), 2, Some((1920, 1080)), "logical size wins"),
            (None, Some(((1366, 768), 60_000)), 1, Some((1366, 768)), "the current mode is the fallback"),
            (None, None, 1, None, "neither yields no screen"),
        ] {
            let mut facts = facts(Some("eDP-1"));
            facts.logical_size = logical;
            facts.current_mode = mode;
            facts.scale_factor = scale;
            let screen = screen_entry(0, &facts);
            assert_eq!(screen.as_ref().map(|s| (s.width, s.height)), expected, "{case}");
            if let Some(screen) = screen {
                assert_eq!(screen.scale, scale, "{case}");
            }
        }
    }

    #[test]
    fn the_screens_payload_is_the_array_of_field_tables_a_config_loops_over() {
        let mut dp = facts(Some("DP-1"));
        dp.position = (1920, 0);
        dp.description = Some("Dell Inc. DELL U2720Q 1234 (DP-1)".to_string());
        let screens = [screen_entry(0, &facts(Some("eDP-1"))).unwrap(), screen_entry(1, &dp).unwrap()];

        // `description` is optional in `wl_output` v4; `null` reaches Lua as an absent key.
        assert_eq!(
            screens_payload(&screens),
            serde_json::json!([
                { "name": "eDP-1", "x": 0, "y": 0, "width": 1920, "height": 1080, "scale": 1,
                  "fractional_scale": 1.0, "refresh": 60.0, "orientation": "normal",
                  "model": "TEST", "description": null },
                { "name": "DP-1", "x": 1920, "y": 0, "width": 1920, "height": 1080, "scale": 1,
                  "fractional_scale": 1.0, "refresh": 60.0, "orientation": "normal",
                  "model": "TEST", "description": "Dell Inc. DELL U2720Q 1234 (DP-1)" },
            ])
        );
    }

    /// The new instances' trees come from the config still applied, or a hidden panel would map blank
    /// and take every click.
    #[test]
    fn an_output_added_while_the_config_is_broken_gets_resolved_surfaces() {
        let (mut app, dir, mut queue, mock) = App::test_app_with_wire(
            r#"local function p(id, visible) return panel { id = id, layer = "top", output = "all", width = 100,
                    height = 32, visible = visible, child = rect {} } end
                return { p("bar", true), p("launcher", false) }"#,
        );
        for id in ["bar@TEST", "launcher@TEST"] {
            app.destroy_surface_by_id(id);
        }
        app.client.re_resolve_if_dirty();
        std::fs::write(dir.path().join("shell.lua"), "error('mid-edit')").unwrap();
        // `mode` 1 (current, width, height, mHz), then `done` 2: the mock's output becomes a screen.
        let output = app.output_state.outputs().next().unwrap().id().protocol_id();
        mock.send(output, 1, &[1u32, 1920, 1080, 60_000].map(u32::to_ne_bytes).concat());
        mock.send(output, 2, &[]);
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(app.surfaces.len(), 2);
        app.client.re_resolve_if_dirty();
        app.apply_resolved_surface_state();
        for (surface, shown) in app.surfaces.iter().zip([true, false]) {
            assert!(app.client.scene().surface(&surface.surface_id).is_some(), "{}", surface.surface_id);
            assert_eq!(surface.role.wl_surface().is_some(), shown, "{}", surface.surface_id);
        }
    }
}
