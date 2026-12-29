//! The wheel: a scroll signal's offset (ADR-0069) or a node's `on_wheel` (ADR-0116 decision 2).

use shared::warn;
use smithay_client_toolkit::seat::pointer::AxisScroll;

use super::target::{on_wheel, on_wheel_x};
use super::*;
use crate::layout::scene::MainAxis;
use crate::lua::call_logged;
use crate::lua::signal::Signal;

/// Mouse-wheel notch size in logical pixels (ADR-0069 decision 6): flat 39, about three
/// lines of 13px text. A per-container step would need a font size. Touchpad pixels divide by it
/// only for `on_wheel` fractions.
const WHEEL_STEP_PIXELS: f32 = 39.0;

const VALUE120_PER_NOTCH: f32 = 120.0;

/// Scroll distance in logical pixels (ADR-0069 decision 6). `value120` (120 per notch) wins, as in
/// [`wheel_steps`]: pixels sent with it are the same motion. A touchpad sends `pixels` alone, used as sent.
fn wheel_delta(pixels: f64, value120: i32) -> f32 {
    if value120 != 0 {
        return value120 as f32 / VALUE120_PER_NOTCH * WHEEL_STEP_PIXELS;
    }
    pixels as f32
}

/// Whole notches may ease under `animate.scroll`. A high-resolution wheel's fractions arrive many
/// to a notch and follow the hand like a touchpad's pixels, rather than restart the run each event.
fn is_notch(value120: i32) -> bool {
    value120 != 0 && value120 % VALUE120_PER_NOTCH as i32 == 0
}

/// `on_wheel`'s notches (ADR-0116 decision 2 amendment), positive for a scroll up or to the left. `value120`
/// wins: a wheel's pixels are not `WHEEL_STEP_PIXELS` per notch.
fn wheel_steps(pixels: f64, value120: i32) -> f32 {
    if value120 != 0 {
        return -(value120 as f32) / VALUE120_PER_NOTCH;
    }
    -(pixels as f32) / WHEEL_STEP_PIXELS
}

/// The `WheelScroll` table: what the compositor said of one axis; a field it did not send stays `nil`.
fn scroll_table(lua: &Lua, axis: &AxisScroll, source: Option<wl_pointer::AxisSource>) -> mlua::Result<mlua::Table> {
    use wl_pointer::{AxisRelativeDirection, AxisSource};
    let table = lua.create_table()?;
    let name = source.and_then(|source| match source {
        AxisSource::Wheel | AxisSource::WheelTilt => Some("wheel"),
        AxisSource::Finger => Some("finger"),
        AxisSource::Continuous => Some("continuous"),
        _ => None,
    });
    table.set("source", name)?;
    table.set("inverted", axis.relative_direction.map(|direction| direction == AxisRelativeDirection::Inverted))?;
    Ok(table)
}

/// The signal and axis `node` scrolls by.
pub(super) fn scroll_of(node: &layout::ResolvedNode) -> Option<(Signal, MainAxis)> {
    let signal = layout::node::signal_at(&node.properties, "scroll")?;
    Some((signal, layout::scene::main_axis_of(node.kind, &node.properties).ok()??))
}

/// Deepest scrollable node in a hit path: its depth, signal and axis.
fn scroll_holder(path: &[&layout::ResolvedNode]) -> Option<(usize, Signal, MainAxis)> {
    path.iter().enumerate().rev().find_map(|(depth, node)| {
        let (signal, axis) = scroll_of(node)?;
        Some((depth, signal, axis))
    })
}

/// A touchpad scroll under way: the signal and the fingers' cumulative travel, sampled by the `on_drag`
/// velocity sampler. A touchscreen's finger keeps its own.
pub(in crate::wayland) struct Fingers {
    signal: Signal,
    travel: f64,
    motion: Motion,
}

impl Fingers {
    /// Tracks finger-source motion; any other source, or another signal, starts over. On `stop`
    /// returns the signal and the px/s the fingers left with.
    fn feed(
        state: &mut Option<Self>,
        time: u32,
        source: Option<wl_pointer::AxisSource>,
        moved: Option<(Signal, f32)>,
        stop: bool,
    ) -> Option<(Signal, f32)> {
        if source != Some(wl_pointer::AxisSource::Finger) {
            *state = None;
            return None;
        }
        if let Some((signal, delta)) = moved {
            if state.as_ref().is_none_or(|held| held.signal.cell_id() != signal.cell_id()) {
                *state = Some(Self { signal, travel: 0.0, motion: Motion::default() });
            }
            if let Some(held) = state {
                held.travel += f64::from(delta);
                held.motion.velocity(Some((time, (held.travel, 0.0))));
            }
        }
        let mut held = state.take_if(|_| stop)?;
        // The lift is a sample too: fingers that rested before it read as still.
        let (velocity, _) = held.motion.velocity(Some((time, (held.travel, 0.0))));
        Some((held.signal, velocity as f32))
    }
}

impl App {
    /// Feeds one axis event to [`Fingers`]; on the lift, sends the offset coasting.
    pub(in crate::wayland::input) fn coast_after_fingers(
        &mut self,
        time: u32,
        source: Option<wl_pointer::AxisSource>,
        moved: Option<(Signal, f32)>,
        stop: bool,
    ) {
        let Some((signal, velocity)) = Fingers::feed(&mut self.finger_scroll, time, source, moved, stop) else {
            return;
        };
        self.coast(&signal, velocity);
    }

    pub(super) fn coast(&mut self, signal: &Signal, velocity: f32) {
        let flung = self.client.fling(signal, velocity, std::time::Instant::now());
        if !flung.is_empty() {
            self.mark_surfaces_stale(&flung);
        }
    }

    /// A press stops a glide under the pointer.
    pub(in crate::wayland::input) fn stop_glide_under(&mut self, index: usize, position: (f64, f64)) {
        let Some(tree) = self.client.scene().surface(&self.surfaces[index].surface_id) else { return };
        let path = layout::hit::hit_path(tree, crate::geometry::LogicalPoint::from_position(position));
        let moving = path.iter().filter(|node| layout::node::scroll_target(&node.tweens).is_some());
        let gliding: Vec<_> = moving.filter_map(|node| scroll_of(node)).collect();
        for (signal, _) in gliding {
            self.client.stop_scroll(&signal);
        }
    }

    /// Apply one wheel event to the deepest scrollable or `on_wheel` node (ADR-0116 decision 2).
    /// Use `value120` or touchpad pixels (ADR-0069 decision 6); ignore deprecated `discrete`:
    /// a seat below version 8 sends it with pixels and no `value120`, so a notch there moves by its pixels.
    /// Innermost wins with no parent chaining: a wheel over a list stops there at its end, unlike
    /// browser chaining to the parent; no config needs those edge cases. The offset written is
    /// unclamped: `layout::scene` owns the bound and writes back what it used. Returns the signal moved
    /// and the distance, for a fling to measure.
    /// `on_wheel` receives the vertical axis only, `on_wheel_x` the horizontal one, each apart from the other.
    pub(in crate::wayland::input) fn scroll_at(
        &mut self,
        index: usize,
        position: (f64, f64),
        horizontal: &AxisScroll,
        vertical: &AxisScroll,
        source: Option<wl_pointer::AxisSource>,
    ) -> Option<(crate::lua::signal::Signal, f32)> {
        let surface_id = self.surfaces[index].surface_id.clone();
        let tree = self.client.scene().surface(&surface_id)?;
        let point = crate::geometry::LogicalPoint::from_position(position);
        let path = layout::hit::hit_path(tree, point);
        // Deepest scrollable under the pointer wins.
        let scrollable = scroll_holder(&path);
        let wheel = wheel_target(&path, on_wheel);
        let across = wheel_target(&path, on_wheel_x).filter(|(depth, ..)| {
            path[*depth..].iter().filter_map(|node| scroll_of(node)).all(|(_, axis)| axis == MainAxis::Vertical)
        });
        // A multiline field deeper than both scrolls its own rows while it has rows to scroll.
        let field = path.iter().rposition(|node| node.kind == "textfield").filter(|depth| {
            scrollable.as_ref().is_none_or(|(scroll_depth, ..)| depth > scroll_depth)
                && wheel.as_ref().is_none_or(|(wheel_depth, ..)| depth > wheel_depth)
        });
        let field = field.map(|depth| path[depth].id);
        let across_taken = across.is_some();
        if let Some((_, rect, on_wheel_x)) = across {
            self.fire_on_wheel(&surface_id, "on_wheel_x", &on_wheel_x, rect, horizontal, source);
        }
        if let Some(id) = field
            && self.wheel_field(&surface_id, id, wheel_delta(vertical.absolute, vertical.value120))
        {
            return None;
        }
        if let Some((depth, rect, on_wheel)) = wheel
            && scrollable.as_ref().is_none_or(|(scroll_depth, ..)| depth > *scroll_depth)
        {
            self.fire_on_wheel(&surface_id, "on_wheel", &on_wheel, rect, vertical, source);
            return None;
        }
        let (_, signal, axis) = scrollable?;
        let (pixels, steps) = match axis {
            MainAxis::Horizontal if across_taken => (0.0, 0),
            MainAxis::Horizontal => (horizontal.absolute, horizontal.value120),
            MainAxis::Vertical => (vertical.absolute, vertical.value120),
        };
        let delta = wheel_delta(pixels, steps);
        if delta == 0.0 {
            return None;
        }
        self.move_scroll(&signal, delta, is_notch(steps));
        Some((signal, delta))
    }

    fn fire_on_wheel(
        &self,
        surface_id: &str,
        name: &str,
        handler: &Function,
        rect: LogicalRect,
        axis: &AxisScroll,
        source: Option<wl_pointer::AxisSource>,
    ) {
        let steps = wheel_steps(axis.absolute, axis.value120);
        if steps == 0.0 {
            return;
        }
        let lua = self.client.lua();
        let arguments = rect_table(lua, rect).and_then(|rect| {
            Ok((rect, steps, modifiers_table(lua, self.modifiers_held())?, scroll_table(lua, axis, source)?))
        });
        match arguments {
            Ok(arguments) => call_logged(handler, arguments, format_args!("{surface_id}: {name}")),
            Err(e) => warn!("{surface_id}: could not build {name}'s arguments: {e}"),
        }
    }

    pub(super) fn move_scroll(&mut self, signal: &Signal, delta: f32, notch: bool) {
        let moved = self.client.wheel(signal, delta, notch, std::time::Instant::now());
        // A pass would re-resolve nothing a scroll changes; the tree's own rects are enough.
        if !moved.is_empty() {
            self.mark_surfaces_stale(&moved);
            self.apply_resolved_surface_state_for(&[&moved]);
            self.refresh_hover_after_layout();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0069 decision 6.
    #[test]
    fn a_touchpads_pixels_are_used_as_sent_and_a_wheels_steps_are_converted_without_narrowing() {
        assert_eq!(wheel_delta(17.5, 0), 17.5, "a touchpad reports a distance and it is taken");
        assert_eq!(wheel_delta(-17.5, 0), -17.5, "including upward");
        assert_eq!(wheel_delta(0.0, 120), WHEEL_STEP_PIXELS, "one notch is one step");
        assert_eq!(wheel_delta(0.0, -240), -2.0 * WHEEL_STEP_PIXELS, "two notches up");
        assert_eq!(wheel_delta(0.0, 60), WHEEL_STEP_PIXELS / 2.0, "high-resolution wheels send fractions of a notch");
        // A compositor sending both is sending the same motion twice: the notches win.
        assert_eq!(wheel_delta(15.0, 120), WHEEL_STEP_PIXELS);
        assert_eq!(wheel_delta(0.0, 0), 0.0, "an event carrying no motion scrolls nothing");
        // Reachable rather than absurd: `AxisScroll::merge` sums `value120` across every axis event
        // queued before the next `Frame` (smithay-client-toolkit 0.21.1), so one frame of dispatch
        // lag behind a fast wheel accumulates past `i16::MAX`. Narrowing it to an `i16` turned that
        // into a delta of zero, so a hard flick scrolled nothing.
        assert_eq!(wheel_delta(0.0, 120 * 400), 400.0 * WHEEL_STEP_PIXELS, "a large step count still scrolls");
    }

    /// Fingers lifting at speed coast; a rest before the lift, a wheel or a hard stop do not.
    #[test]
    fn only_finger_motion_leaves_a_speed_and_the_lift_reads_it() {
        use wl_pointer::AxisSource::{Finger, Wheel};
        let lua = crate::layout::node::scene_lua();
        let signal: mlua::AnyUserData = lua.load(r#"return scroll("s")"#).eval().unwrap();
        let signal = crate::lua::signal::from_userdata(&signal).unwrap();
        let moved = |delta| Some((signal.clone(), delta));
        let mut state = None;
        assert!(Fingers::feed(&mut state, 1000, Some(Finger), moved(10.0), false).is_none(), "moving, not lifted");
        Fingers::feed(&mut state, 1050, Some(Finger), moved(20.0), false);
        let (_, speed) = Fingers::feed(&mut state, 1060, Some(Finger), None, true).expect("a lift");
        assert!((speed - 20.0 / 0.06).abs() < 0.1, "20 px after the first sample, over its 60 ms: {speed}");
        assert!(state.is_none(), "the lift ends the gesture");

        Fingers::feed(&mut state, 2000, Some(Finger), moved(10.0), false);
        Fingers::feed(&mut state, 2050, Some(Finger), moved(10.0), false);
        let (_, speed) = Fingers::feed(&mut state, 2400, Some(Finger), None, true).expect("a lift");
        assert_eq!(speed, 0.0, "a rest before the lift reads still");

        Fingers::feed(&mut state, 3000, Some(Finger), moved(10.0), false);
        assert!(Fingers::feed(&mut state, 3050, Some(Wheel), moved(39.0), false).is_none());
        assert!(state.is_none(), "a wheel notch ends finger tracking");
        assert!(Fingers::feed(&mut state, 3060, Some(Wheel), None, true).is_none(), "and never flings");
    }

    #[test]
    fn a_press_on_a_resting_row_stops_the_list_gliding_around_it() {
        let mut wire = crate::wayland::test_support::Wire::new(
            r#"list = scroll("list")
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = column {
                width = 200, height = 100, scroll = list, children = {
                    row { width = 200, height = 40, scroll = scroll("row"), children = {
                        rect { width = 60, height = 40, on_click = function() end } } },
                    rect { width = 200, height = 900 } } } }"#,
        );
        wire.app.set_surface_size(0, (200, 100));
        wire.app.client.re_resolve_if_dirty();
        let list: mlua::AnyUserData = wire.app.client.lua().load("return list").eval().unwrap();
        wire.app.coast(&crate::lua::signal::from_userdata(&list).unwrap(), 400.0);
        let gliding = |app: &App| app.client.scene().surface("bar@TEST").unwrap().animating();
        assert!(gliding(&wire.app));
        let press = PointerEventKind::Press { time: 0, button: BTN_LEFT, serial: 1 };
        wire.app.pointer_event(0, (30.0, 20.0), &press, false);
        assert!(!gliding(&wire.app));
    }

    #[test]
    fn wheel_steps_are_notches_positive_for_a_scroll_up() {
        assert_eq!(wheel_steps(0.0, -120), 1.0, "one notch up is +1");
        assert_eq!(wheel_steps(0.0, 240), -2.0, "two notches down are -2");
        assert_eq!(wheel_steps(-WHEEL_STEP_PIXELS as f64 / 2.0, 0), 0.5, "a touchpad swipe is a fraction of a notch");
        assert_eq!(wheel_steps(0.0, 0), 0.0);
        assert_eq!(wheel_steps(15.0, 120), -1.0, "value120 wins over pixels sent with it");
    }

    #[test]
    fn horizontal_motion_reaches_on_wheel_x_and_leaves_vertical_handlers_and_rows_as_they_were() {
        let mut wire = crate::wayland::test_support::Wire::new(
            r#"log = {}
            x = scroll("x")
            local function note(name) return function(_, steps) log[#log + 1] = name .. " " .. steps end end
            local function tile(props) props.width, props.height = 60, 40 return rect(props) end
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 80, child = column {
                width = 200, on_wheel = note("y"), on_wheel_x = note("outer"), children = {
                row { width = 200, scroll = x, on_wheel_x = note("row"), children = {
                    tile { on_wheel_x = note("card") }, tile { on_wheel = note("vertical") }, tile {}, tile {} } },
                rect { width = 200, height = 40 } } } }"#,
        );
        wire.app.set_surface_size(0, (200, 80));
        wire.app.client.re_resolve_if_dirty();
        let mut wheel = |at, across, up| {
            let axis = |absolute| AxisScroll { absolute, ..Default::default() };
            wire.app.scroll_at(0, at, &axis(across), &axis(up), None);
            let log = wire.log();
            (log, wire.app.client.lua().load("return x:get()").eval::<f32>().unwrap())
        };
        assert_eq!(wheel((30.0, 20.0), -39.0, 0.0), ("card 1.0".into(), 0.0), "positive toward the start");
        assert_eq!(wheel((30.0, 20.0), 78.0, 39.0), ("card -2.0".into(), 0.0), "the row takes neither");
        assert_eq!(wheel((90.0, 20.0), 39.0, 0.0), (String::new(), 0.0), "`on_wheel` holds it from the row, silent");
        assert_eq!(wheel((150.0, 20.0), 39.0, 0.0), (String::new(), 39.0), "on one node the scroll wins");
        assert_eq!(wheel((50.0, 60.0), 39.0, 78.0), ("outer -1.0, y -2.0".into(), 39.0), "each axis its own");
    }

    /// Fingers up under natural scrolling: the compositor sends a scroll down, marked inverted.
    #[test]
    fn wheel_handlers_hear_the_source_and_their_own_axis_direction() {
        use wl_pointer::{AxisRelativeDirection::*, AxisSource::*};
        let mut wire = crate::wayland::test_support::Wire::new(
            r#"log = {}
            local function note(name) return function(_, steps, held, scroll)
                assert(held.ctrl == false)
                log[#log + 1] = table.concat({ name, steps, tostring(scroll.source), tostring(scroll.inverted) }, " ")
            end end
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 80, child = rect {
                width = 200, height = 80, on_wheel = note("y"), on_wheel_x = note("x") } }"#,
        );
        wire.app.set_surface_size(0, (200, 80));
        wire.app.client.re_resolve_if_dirty();
        let mut scroll = |source, x, y| {
            let axis = |relative_direction| AxisScroll { absolute: 39.0, relative_direction, ..Default::default() };
            let kind = PointerEventKind::Axis { time: 1, horizontal: axis(x), vertical: axis(y), source };
            wire.app.pointer_event(0, (30.0, 20.0), &kind, false);
            wire.log()
        };
        assert_eq!(scroll(Some(Finger), Some(Identical), Some(Inverted)), "x -1.0 finger false, y -1.0 finger true");
        assert_eq!(scroll(Some(Wheel), Some(Inverted), Some(Identical)), "x -1.0 wheel true, y -1.0 wheel false");
        assert_eq!(scroll(Some(WheelTilt), None, Some(Inverted)), "x -1.0 wheel nil, y -1.0 wheel true");
        assert_eq!(scroll(Some(Continuous), None, None), "x -1.0 continuous nil, y -1.0 continuous nil");
        assert_eq!(scroll(None, None, None), "x -1.0 nil nil, y -1.0 nil nil", "a compositor that says nothing");
    }
}
