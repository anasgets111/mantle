//! A touchscreen: one finger at a time is the left button, through the paths `wl_pointer` reaches. A tap
//! clicks, a finger held still right-clicks, one along a `scroll` container scrolls it. None hovers.

use std::time::{Duration, Instant};

use smithay_client_toolkit::seat::touch::TouchHandler;
use wayland_client::protocol::wl_touch::WlTouch;

use super::drag_out::THRESHOLD;
use super::wheel::scroll_of;
use super::*;
use crate::layout::scene::{MainAxis, room_of};
use crate::lua::signal::Signal;

/// How long a still finger takes to claim the press from a scroll, and to lift as a right click.
const HOLD: Duration = Duration::from_millis(500);
/// Hyprland sends no `wl_touch.cancel`, so there a finger silent this long is gone when another lands.
const SILENT_MS: u32 = 1000;

/// A finger's place at a time on the compositor's millisecond clock.
#[derive(Clone, Copy)]
struct Touched {
    time: u32,
    position: (f64, f64),
}

/// The finger that acts; others do nothing until it lifts.
pub(in crate::wayland) struct Finger {
    pub(super) id: i32,
    surface_id: String,
    serial: u32,
    down: Touched,
    last: Touched,
    /// From where it came down, so a flick of two events has a speed.
    motion: Motion,
    since: Instant,
    /// It may still tap or hold: it has not moved [`THRESHOLD`], nor closed a popup by coming down on its opener.
    pub(super) still: bool,
    role: Role,
}

enum Role {
    /// Over these scroll containers with room, innermost first. Nothing is pressed until the finger
    /// moves, lifts or stays.
    Undecided(Vec<(Signal, MainAxis)>),
    Pressed,
    Scrolling(Signal, MainAxis),
}

fn along(axis: MainAxis, (x, y): (f64, f64)) -> f64 {
    match axis {
        MainAxis::Horizontal => x,
        MainAxis::Vertical => y,
    }
}

impl App {
    /// Whether what is pressed is a finger's, so the mouse neither moves nor releases it.
    pub(in crate::wayland) fn finger_presses(&self) -> bool {
        self.finger.is_some()
    }

    fn finger_down(&mut self, index: usize, serial: u32, id: i32, down: Touched) {
        let silent = |finger: &Finger| down.time.wrapping_sub(finger.last.time) > SILENT_MS;
        if self.finger.as_ref().is_some_and(|finger| finger.id == id || self.hyprland && silent(finger)) {
            self.finger_cancel();
        }
        if self.finger_presses() || self.another_finger_drags_out(id) {
            return;
        }
        // The mouse may hold a press.
        self.pointer_taken(self.pointer_at.as_ref().map_or(down.position, |&(_, at)| at));
        let surface_id = self.surfaces[index].surface_id.clone();
        let Some(tree) = self.client.scene().surface(&surface_id) else { return };
        let path = layout::hit::hit_path(tree, crate::geometry::LogicalPoint::from_position(down.position));
        let (mut scrolls, mut gliding) = (Vec::new(), None);
        for node in path.iter().rev() {
            if let Some((signal, axis)) = scroll_of(node).filter(|&(_, axis)| room_of(node, axis) > 0.0) {
                if gliding.is_none() && layout::node::scroll_target(&node.tweens).is_some() {
                    gliding = Some((signal.clone(), axis));
                }
                scrolls.push((signal, axis));
            }
        }
        let role = match gliding {
            // A finger on moving content holds it; what it landed on is chance.
            Some((signal, axis)) => {
                self.client.stop_scroll(&signal);
                Role::Scrolling(signal, axis)
            }
            None if scrolls.is_empty() => Role::Pressed,
            None => Role::Undecided(scrolls),
        };
        let pressed = matches!(role, Role::Pressed);
        let mut motion = Motion::default();
        motion.velocity(Some((down.time, down.position)));
        let since = Instant::now();
        self.finger = Some(Finger { id, surface_id, serial, down, last: down, motion, since, still: true, role });
        if pressed {
            self.finger_press();
        }
    }

    pub(in crate::wayland) fn finger_index(&self) -> Option<usize> {
        let finger = self.finger.as_ref()?;
        self.surfaces.iter().position(|surface| surface.surface_id == finger.surface_id)
    }

    /// The left press, where and when the finger came down.
    fn finger_press(&mut self) {
        let Some(index) = self.finger_index() else { return };
        let Some(finger) = self.finger.as_mut() else { return };
        finger.role = Role::Pressed;
        let (Touched { time, position }, serial) = (finger.down, finger.serial);
        self.pointer_event(index, position, &PointerEventKind::Press { time, button: BTN_LEFT, serial }, false);
    }

    fn finger_motion(&mut self, time: u32, id: i32, position: (f64, f64)) {
        let Some(finger) = self.finger.as_mut().filter(|finger| finger.id == id) else { return };
        let from = std::mem::replace(&mut finger.last, Touched { time, position }).position;
        finger.motion.velocity(Some((time, position)));
        let start = finger.down.position;
        let (dx, dy) = (position.0 - start.0, position.1 - start.1);
        finger.still &= dx.hypot(dy) < THRESHOLD;
        let (signal, delta) = match &finger.role {
            Role::Undecided(_) if finger.still => return,
            Role::Undecided(scrolls) => {
                let main = if dx.abs() > dy.abs() { MainAxis::Horizontal } else { MainAxis::Vertical };
                let Some((signal, _)) = scrolls.iter().find(|(_, axis)| *axis == main).cloned() else {
                    self.finger_press();
                    return self.finger_drags(time, position);
                };
                finger.role = Role::Scrolling(signal.clone(), main);
                // Content starts moving from where it is, not with a jump.
                let travel = along(main, start) - along(main, position);
                (signal, travel.signum() * (travel.abs() - THRESHOLD).max(0.0))
            }
            Role::Scrolling(signal, axis) => (signal.clone(), along(*axis, from) - along(*axis, position)),
            Role::Pressed => return self.finger_drags(time, position),
        };
        self.move_scroll(&signal, delta as f32, false);
    }

    fn finger_drags(&mut self, time: u32, position: (f64, f64)) {
        if let Some(index) = self.finger_index() {
            self.press_moved(index, position, time, false);
        }
    }

    /// Whether a finger holds this scroll, so nothing else may fling it.
    pub(super) fn finger_scrolls(&self, signal: &Signal) -> bool {
        let role = self.finger.as_ref().map(|finger| &finger.role);
        matches!(role, Some(Role::Scrolling(held, _)) if held.cell_id() == signal.cell_id())
    }

    fn finger_up(&mut self, serial: u32, time: u32, id: i32) {
        let Some(finger) = self.finger.as_mut().filter(|finger| finger.id == id) else {
            return self.finger_left_drag_out(id);
        };
        let position = finger.last.position;
        let held = time.wrapping_sub(finger.down.time) >= HOLD.as_millis() as u32;
        match &finger.role {
            Role::Undecided(_) => {
                self.finger_press();
                // The lift beat the wake: the press's popup opens now, for `opened` to see. The turn owes its own pass.
                if held && self.client.re_resolve_if_dirty() {
                    self.apply_resolved_surface_state();
                    self.client.mark_dirty();
                }
            }
            Role::Scrolling(signal, axis) => {
                // The lift is a sample too: a finger that rested before it leaves the content still.
                let velocity = along(*axis, finger.motion.velocity(Some((time, position))));
                let signal = signal.clone();
                self.finger = None;
                return self.coast(&signal, -velocity as f32);
            }
            Role::Pressed => {}
        }
        // A press may have handed the window to the compositor.
        let Some((finger, index)) = self.finger.as_ref().zip(self.finger_index()) else {
            self.finger = None;
            return;
        };
        // A right press would close the popup the left one opened.
        let opened = self.transfer.popup_grab_serial == Some(finger.serial);
        let (still, down_serial) = (finger.still, finger.serial);
        let right = held && still && !opened;
        if right || !still {
            (self.armed, self.armed_double) = (None, None);
        }
        let release = |button| PointerEventKind::Release { time, button, serial };
        self.pointer_event(index, position, &release(BTN_LEFT), false);
        if right {
            let press = PointerEventKind::Press { time, button: BTN_RIGHT, serial: down_serial };
            self.pointer_event(index, position, &press, false);
            self.pointer_event(index, position, &release(BTN_RIGHT), false);
        }
        self.finger = None;
    }

    /// The finger is gone without a lift, by `wl_touch.cancel` or with its surface or touchscreen:
    /// its drag ends, and nothing clicks or coasts.
    pub(in crate::wayland) fn finger_cancel(&mut self) {
        if let Some(finger) = &self.finger {
            self.pointer_taken(finger.last.position);
        }
    }

    /// When a finger that has not moved takes the press from the scroll under it.
    pub(in crate::wayland) fn next_finger_deadline(&self) -> Option<Instant> {
        let finger = self.finger.as_ref().filter(|f| f.still && matches!(f.role, Role::Undecided(_)))?;
        Some(finger.since + HOLD)
    }

    /// Whether the finger pressed.
    pub(in crate::wayland) fn wake_finger(&mut self, now: Instant) -> bool {
        let due = self.next_finger_deadline().is_some_and(|due| due <= now);
        if due {
            self.finger_press();
        }
        due
    }
}

impl TouchHandler for App {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        serial: u32,
        time: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        if let Some(index) = self.index_of_surface(&surface) {
            self.finger_down(index, serial, id, Touched { time, position });
        }
    }

    fn up(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, serial: u32, time: u32, id: i32) {
        self.finger_up(serial, time, id);
    }

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, time: u32, id: i32, at: (f64, f64)) {
        self.finger_motion(time, id, at);
    }

    fn shape(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64, _: f64) {}

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch) {
        self.finger_cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::test_support::Wire;

    /// `bar`, 200 x 100, scrolls a column of 400 px by `s`: a button at y 0..50, a slider at 50..100.
    /// `read` lays a text out from the offset, so every scroll waits for a pass.
    const SHELL: &str = r#"
        log = {}
        s, x, read = scroll("s"), scroll("x"), state("read", false)
        function put(...) log[#log + 1] = table.concat({ ... }, " ") end
        function drag(name)
            return function(_, p, phase, _, v) put(name, phase, math.floor(p.x), math.floor(p.y), v.x == 0 and v.y == 0 and "still" or "fast") end
        end
        return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = column {
            width = 200, height = 100, scroll = s, children = {
            rect { width = 200, height = 50, hover = hover("h"), on_hover = function() put("hover") end,
                on_press = function(_, button) put("press", button) end,
                on_click = function(_, button) put("click", button) end, on_drag = drag("button") },
            rect { width = 200, height = 50, on_drag = drag("slider") },
            row { width = 200, height = 20, scroll = x, children = { rect { width = 900, height = 20 } } },
            text { height = 280, content = read:map(function(on) return on and tostring(s:get()) or "" end) },
        } } }
    "#;

    struct Touch {
        wire: Wire,
        touch: u32,
        seat: u32,
    }

    impl Touch {
        fn new(config: &str) -> Self {
            let mut wire = Wire::new(config);
            for index in 0..wire.app.surfaces.len() {
                wire.app.map_on_configure(index);
            }
            wire.app.set_surface_size(0, (200, 100));
            let seat = wire.app.seat_state.seats().next().unwrap().id().protocol_id();
            let mut touch = Self { wire, touch: 0, seat };
            touch.event(seat, 0, &[4]);
            touch.wire.roundtrip();
            touch.touch = *touch.wire.requests(seat, 2).last().expect("wl_seat.get_touch");
            touch
        }

        fn event(&mut self, object: u32, opcode: u16, args: &[u32]) {
            let bytes: Vec<u8> = args.iter().flat_map(|arg| arg.to_ne_bytes()).collect();
            self.wire.mock.send(object, opcode, &bytes);
            self.wire.roundtrip();
        }

        /// A `wl_touch` event, held back until [`Self::frame`].
        fn send(&mut self, opcode: u16, args: &[u32]) {
            self.event(self.touch, opcode, args);
        }

        fn surface(&self, index: usize) -> u32 {
            self.wire.app.surfaces[index].role.wl_surface().unwrap().id().protocol_id()
        }

        /// A `wl_pointer` on the button at 50, 20.
        fn mouse(&mut self) -> u32 {
            self.event(self.seat, 0, &[5]);
            self.wire.roundtrip();
            let mouse = *self.wire.requests(self.seat, 0).last().expect("wl_seat.get_pointer");
            self.event(mouse, 0, &[1, self.surface(0), 50 * 256, 20 * 256]);
            self.event(mouse, 5, &[]);
            self.log();
            mouse
        }

        fn click(&mut self, mouse: u32, down: bool) {
            self.event(mouse, 3, &[2, 1030, BTN_LEFT, u32::from(down)]);
            self.event(mouse, 5, &[]);
        }

        fn frame(&mut self) {
            self.send(3, &[]);
            self.wire.app.client.re_resolve_if_dirty();
        }

        /// Finger `id` comes down at the first `(time, x, y)` and moves through the rest.
        fn finger_on(&mut self, index: usize, id: u32, path: &[(u32, u32, u32)]) {
            let surface = self.surface(index);
            for (at, &(time, x, y)) in path.iter().enumerate() {
                match at {
                    0 => self.send(0, &[time, time, surface, id, x * 256, y * 256]),
                    _ => self.send(2, &[time, id, x * 256, y * 256]),
                }
                self.frame();
            }
        }

        fn finger(&mut self, id: u32, path: &[(u32, u32, u32)]) {
            self.finger_on(0, id, path);
        }

        fn up(&mut self, time: u32, id: u32) {
            self.send(1, &[time, time, id]);
            self.frame();
        }

        /// Finger `id` drags the button to 70, 20.
        fn drags(&mut self, id: u32) {
            self.finger(id, &[(1000, 50, 20), (1016, 70, 20)]);
            self.log();
        }

        fn log(&self) -> String {
            let log = self.wire.app.lua_log().join(", ");
            self.lua::<()>("log = {}");
            log
        }

        fn lua<T: mlua::FromLuaMulti>(&self, code: &str) -> T {
            self.wire.app.client.lua().load(code).eval().unwrap()
        }

        fn offset(&self) -> f32 {
            self.lua("return s:get()")
        }

        fn coasting(&self) -> bool {
            self.wire.app.client.scene().surface("bar@TEST").unwrap().animating()
        }
    }

    #[test]
    fn over_a_scroll_a_tap_clicks_without_hover_and_a_finger_across_the_axis_drags() {
        let mut t = Touch::new(SHELL);
        t.finger(0, &[(1000, 50, 20), (1010, 52, 27)]);
        assert_eq!(t.log(), "", "it may yet scroll");
        t.up(1050, 0);
        assert_eq!(t.log(), "press left, button start 50 20 still, button end 52 27 fast, click left");
        t.finger(0, &[(1100, 50, 70), (1116, 58, 70), (1132, 80, 40)]);
        assert_eq!(t.log(), "slider start 50 20 still, slider move 58 20 fast, slider move 80 -10 fast");
        assert!(t.offset() == 0.0 && t.wire.app.pointer_at.is_none());
        t.up(1140, 0);
        t.log();
        t.finger(0, &[(1200, 50, 20), (1216, 58, 20), (1232, 50, 20)]);
        t.up(1240, 0);
        assert!(t.log().ends_with("button end 50 20 still"), "back where it pressed, it still dragged");
    }

    /// Two moves in all: the first is past the slop already.
    #[test]
    fn a_short_flick_coasts() {
        let mut t = Touch::new(SHELL);
        t.finger(0, &[(1000, 50, 90), (1016, 50, 50)]);
        t.up(1024, 0);
        assert!(t.offset() == 32.0 && t.coasting());
    }

    #[test]
    fn the_touchpad_and_the_wheel_leave_a_fingers_scroll_alone() {
        let mut t = Touch::new(SHELL);
        let mouse = t.mouse();
        let scroll = |t: &mut Touch, source: u32, events: &[(u16, &[u32])]| {
            t.event(mouse, 6, &[source]);
            events.iter().for_each(|(opcode, args)| t.event(mouse, *opcode, args));
            t.event(mouse, 5, &[]);
        };
        let (touchpad, wheel, down) = (1, 0, 10 * 256);
        scroll(&mut t, touchpad, &[(4, &[980, 0, down])]);
        scroll(&mut t, touchpad, &[(4, &[990, 0, down])]);
        scroll(&mut t, touchpad, &[(7, &[991, 0])]);
        assert!(t.offset() == 20.0 && t.coasting(), "with no finger down the touchpad flings it");
        t.finger(0, &[(1000, 50, 90), (1016, 50, 70), (1032, 50, 50)]);
        scroll(&mut t, touchpad, &[(4, &[1033, 0, down])]);
        scroll(&mut t, touchpad, &[(4, &[1043, 0, down])]);
        scroll(&mut t, touchpad, &[(7, &[1044, 0])]);
        assert!(t.offset() == 80.0 && !t.coasting(), "a list under a finger is not flung");
        scroll(&mut t, wheel, &[(9, &[0, 120]), (4, &[1045, 0, down])]);
        t.up(1048, 0);
        assert!(t.coasting(), "the finger's own speed is left");
    }

    #[test]
    fn a_finger_along_the_axis_scrolls_past_the_slop_coasts_and_catches_the_glide() {
        let mut t = Touch::new(SHELL);
        t.finger(0, &[(1000, 50, 60), (1016, 52, 48)]);
        assert_eq!(t.offset(), 4.0, "12 px less the 8 that told a scroll from a tap");
        t.send(2, &[1032, 0, 90 * 256, 28 * 256]);
        t.up(1040, 0);
        assert!(t.offset() == 24.0 && t.coasting());
        t.finger(0, &[(1100, 50, 20)]);
        assert!(!t.coasting(), "a finger stops it");
        t.send(2, &[1110, 0, 50 * 256, 19 * 256]);
        t.up(1700, 0);
        assert_eq!(t.offset(), 25.0, "and holds it from the first pixel");
        assert!(!t.coasting(), "a finger that rested leaves it still");
        t.finger(0, &[(2000, 50, 20), (2016, 50, 40)]);
        assert_eq!(t.offset(), 13.0, "back again");
        assert_eq!(t.log(), "", "nothing was pressed");
    }

    /// The lift may come in the batch of the last moves, before a pass shows where they scrolled to.
    #[test]
    fn a_coast_starts_from_the_offset_the_finger_left() {
        let mut t = Touch::new(SHELL);
        t.lua::<()>("read:set(true)");
        t.wire.app.client.re_resolve_if_dirty();
        t.send(0, &[1, 1000, t.surface(0), 0, 50 * 256, 90 * 256]);
        for (time, y) in [(1016, 60), (1032, 40)] {
            t.send(2, &[time, 0, 50 * 256, y * 256]);
        }
        t.send(1, &[2, 1040, 0]);
        assert_eq!(t.offset(), 42.0);
        t.wire.app.client.advance_scrolls(&["bar@TEST".into()], std::time::Instant::now());
        assert!(t.offset() >= 42.0, "jumped back to {}", t.offset());
    }

    #[test]
    fn the_innermost_scroll_along_the_fingers_axis_moves() {
        let mut t = Touch::new(SHELL);
        t.lua::<()>("s:scroll_to(40)");
        t.wire.app.client.re_resolve_if_dirty();
        t.finger(0, &[(1000, 100, 70), (1010, 80, 68)]);
        assert_eq!((t.lua::<f32>("return x:get()"), t.offset()), (12.0, 40.0));
        t.send(4, &[]);
        t.finger(0, &[(2000, 100, 70), (2010, 98, 50)]);
        assert_eq!((t.lua::<f32>("return x:get()"), t.offset()), (12.0, 52.0));
    }

    #[test]
    fn a_finger_held_still_takes_the_press_and_right_clicks_or_drags() {
        let (mut t, before) = (Touch::new(SHELL), Instant::now());
        t.finger(0, &[(1000, 50, 20)]);
        let due = t.wire.app.next_finger_deadline().unwrap();
        assert!(!t.wire.app.wake_finger(before));
        assert!(t.wire.app.wake_finger(due));
        assert_eq!(t.log(), "press left, button start 50 20 still");
        assert_eq!(t.wire.app.next_finger_deadline(), None);
        t.up(1500, 0);
        assert_eq!(t.log(), "button end 50 20 still, press right, click right");
        t.finger(0, &[(2000, 50, 20)]);
        t.up(2499, 0);
        assert!(t.log().ends_with("click left"), "1 ms short");
        t.finger(0, &[(3000, 50, 20)]);
        t.wire.app.wake_finger(t.wire.app.next_finger_deadline().unwrap());
        t.log();
        t.send(2, &[3600, 0, 50 * 256, 60 * 256]);
        t.up(4300, 0);
        assert_eq!(t.log(), "button move 50 60 still, button end 50 60 still", "a held finger drags along the scroll");
        assert_eq!(t.offset(), 0.0);
    }

    #[test]
    fn a_cancelled_drag_ends_at_rest_and_clicks_and_coasts_nowhere() {
        let mut t = Touch::new(SHELL);
        t.drags(0);
        t.send(4, &[]);
        t.up(1050, 0);
        assert_eq!(t.log(), "button end 70 20 still");
        t.finger(0, &[(2000, 50, 80), (2016, 50, 60), (2032, 50, 40)]);
        t.send(4, &[]);
        assert!(t.offset() == 32.0 && !t.coasting());
    }

    /// Hyprland sends no cancel, so there silence is all that says the finger is gone.
    #[test]
    fn a_lost_cancel_holds_a_drag_no_longer_than_the_next_touch_or_mouse_press() {
        let mut t = Touch::new(SHELL);
        t.drags(0);
        t.finger(0, &[(1020, 50, 20)]);
        t.up(1030, 0);
        assert!(t.log().starts_with("button end 70 20 still, press left"), "the same finger comes down again");
        t.drags(1);
        t.finger(0, &[(2016, 50, 70), (2017, 80, 70)]);
        t.up(2018, 0);
        assert_eq!(t.log(), "", "a second finger does nothing beside one that moved a second ago");
        t.finger(0, &[(9000, 50, 20)]);
        t.up(9010, 0);
        assert_eq!(t.log(), "", "nor beside one that rests: the compositor would have said it is gone");
        t.wire.app.hyprland = true;
        t.finger(0, &[(2016, 50, 20)]);
        assert_eq!(t.log(), "");
        t.up(2016, 0);
        t.finger(0, &[(2017, 50, 20)]);
        assert_eq!(t.log(), "button end 70 20 still", "Hyprland would not");
        t.send(4, &[]);

        let mouse = t.mouse();
        t.drags(0);
        t.click(mouse, true);
        assert!(t.log().starts_with("button end 70 20 still, press left"));
    }

    /// The mouse parked on a panel moves, leaves and lets go of a button while a finger drags there.
    #[test]
    fn the_mouse_neither_moves_nor_ends_a_fingers_drag() {
        let mut t = Touch::new(SHELL);
        let mouse = t.mouse();
        t.drags(0);
        t.event(mouse, 2, &[1020, 150 * 256, 20 * 256]);
        t.click(mouse, false);
        t.event(mouse, 1, &[5, t.surface(0)]);
        t.event(mouse, 5, &[]);
        assert_eq!(t.log(), "hover", "the pointer left");
        t.event(t.seat, 0, &[4]); // the mouse is unplugged
        t.up(1050, 0);
        assert_eq!(t.log(), "button end 70 20 fast");
        // The other way round, the finger ends what the mouse holds.
        let mouse = t.mouse();
        t.click(mouse, true);
        t.log();
        t.finger(0, &[(2000, 50, 70)]);
        assert_eq!(t.log(), "button end 50 20 still");
    }

    #[test]
    fn a_hidden_surface_and_an_unplugged_touchscreen_let_go() {
        for hidden in [true, false] {
            let mut t = Touch::new(SHELL);
            t.drags(0);
            if hidden {
                t.wire.app.drop_role_object(0);
            } else {
                t.event(t.seat, 0, &[0]);
                t.wire.roundtrip();
                assert!(t.wire.app.touch.is_none() && t.wire.requests(t.touch, 0).len() == 1);
            }
            assert_eq!(t.log(), "button end 70 20 still", "hidden: {hidden}");
            assert!(t.wire.app.finger.is_none() && t.wire.app.armed.is_none());
        }
    }

    /// A popup with a grab over `bar`, whose tile drags out, opened by a tap on the bar's left half.
    const POPUP: &str = r#"
        log = {}
        open = state("open", false)
        function put(...) log[#log + 1] = table.concat({ ... }, " ") end
        return {
            panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = row { scroll = scroll("full"), children = {
                rect { width = 100, height = 100, on_click = function(_, button) put("click", button) open:set(not open:get()) end },
                rect { width = 100, height = 100, on_click = function() put("beside") end },
            } } },
            popup { id = "menu", parent = "bar", visible = open, grab = true, width = 100, height = 40,
                anchor_rect = { x = 0, y = 0, width = 100, height = 100 },
                on_dismiss = function() put("dismissed") open:set(false) end,
                child = rect { width = 100, height = 40, on_click = function() put("inside") end,
                    on_drag_out = function() put("out") return { text = "t", on_end = put } end } },
        }
    "#;

    fn opened() -> (Touch, usize) {
        let mut t = Touch::new(POPUP);
        t.finger(0, &[(100, 50, 50)]);
        assert!(t.wire.app.armed.is_some(), "with no room to scroll it presses at once");
        t.up(120, 0);
        t.wire.app.apply_resolved_surface_state();
        t.wire.app.input_serial = None;
        let menu = t.wire.app.surfaces.iter().position(|surface| surface.surface_id == "menu").unwrap();
        assert_eq!(t.log(), "click left");
        (t, menu)
    }

    #[test]
    fn a_tap_opens_a_grabbing_popup_clicks_in_it_and_dismisses_it_from_the_panel() {
        let (mut t, menu) = opened();
        assert_eq!(t.wire.app.transfer.popup_grab_serial, Some(120), "grabbed by the lift");
        t.finger_on(menu, 0, &[(1000, 50, 20)]);
        t.up(1010, 0);
        assert_eq!(t.log(), "inside");
        t.finger(0, &[(2000, 150, 50)]);
        t.up(2010, 0);
        assert_eq!(t.log(), "dismissed, beside");
        let (mut t, _) = opened();
        t.finger(0, &[(3000, 50, 50)]);
        t.up(3900, 0);
        assert_eq!(t.log(), "dismissed", "held on the opener it closes the popup and does not right-click it open");
    }

    #[test]
    fn a_popup_opened_by_the_press_outlives_the_held_finger() {
        let on_press = POPUP.replace("on_click = function(_, button) put", "on_press = function(_, button) put");
        // Over a list with room, the lift itself presses when it comes before the 500 ms wake.
        for list in ["child = row {", "child = row { width = 60,"] {
            let mut t = Touch::new(&on_press.replacen("child = row {", list, 1));
            t.finger(0, &[(100, 50, 50)]);
            assert_eq!(t.wire.app.next_finger_deadline().is_some(), list.contains("60"));
            t.wire.app.apply_resolved_surface_state();
            t.send(1, &[900, 900, 0]);
            let owed = t.wire.app.client.re_resolve_if_dirty();
            assert!(owed || !list.contains("60"), "the turn still paints what the lift resolved");
            assert_eq!(t.log(), "click left", "its lift presses nothing else, which would close the popup");
            assert!(t.lua::<bool>("return open:get()"));
        }
    }

    #[test]
    fn a_fingers_press_moves_a_window_with_the_touchscreens_seat() {
        let mut t = Touch::new(
            r#"return window { id = "win", child = rect { width = 200, height = 100, on_press = function(_, button)
                if button == "right" then toplevel("win"):show_menu() elseif move then toplevel("win"):move() end
            end } }"#,
        );
        let window = match &t.wire.app.surfaces[0].role {
            crate::wayland::surface::TrackedRole::Window { window: Some(window), .. } => {
                window.xdg_toplevel().id().protocol_id()
            }
            _ => panic!("a shown window"),
        };
        t.finger(0, &[(1000, 50, 20)]);
        t.up(1600, 0);
        t.lua::<()>("move = true");
        t.finger(0, &[(2000, 50, 20)]);
        t.wire.roundtrip();
        let sent = |opcode| t.wire.requests(window, opcode);
        assert_eq!((sent(4), sent(5)), (vec![t.seat], vec![t.seat]), "show_window_menu, move");
    }

    /// One node that hears every press.
    const TILE: &str = r#"
        log = {}
        local function put(...) log[#log + 1] = table.concat({ ... }, " ") end
        return { panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = rect {
            width = 200, height = 100, on_double_click = function() put("double") end,
            on_drag = function(_, p, phase, _, v) put(phase, p.x, v.x == 0 and "still" or "fast") end,
            on_drag_out = function() return out and { text = "t" } end } },
            lock { id = "lock", child = textfield { secure_submit = { capability = "lock", action = "authenticate" } } } }"#;

    #[test]
    fn two_taps_8_px_apart_double() {
        let mut t = Touch::new(TILE);
        for (time, x) in [(1000, 50), (1100, 58)] {
            t.finger(0, &[(time, x, 20)]);
            t.up(time + 20, 0);
        }
        assert!(t.log().ends_with("double"));
        for (time, y) in [(2000, 20), (2100, 29)] {
            t.finger(0, &[(time, 50, y)]);
            t.up(time + 20, 0);
        }
        assert!(!t.log().contains("double"));
    }

    #[test]
    fn a_finger_that_starts_a_drag_out_ends_its_on_drag_at_rest() {
        let mut t = Touch::new(TILE);
        t.lua::<()>("out = true");
        t.finger(0, &[(1000, 50, 20), (1010, 56, 20), (1020, 70, 20)]);
        assert_eq!(t.log(), "start 50.0 still, move 56.0 fast, end 70.0 still");
        assert!(t.wire.app.transfer.drag_out.is_some());
        let qh = t.wire.app.queue_handle.clone();
        t.wire.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
        assert!(t.wire.app.transfer.drag_out.is_none(), "the lock ends it");
        t.finger(0, &[(2000, 50, 20), (2010, 70, 20)]);
        assert_eq!(t.log(), "start 50.0 still, move 70.0 fast", "and lets no other start");
    }

    #[test]
    fn a_press_from_mantle_input_ends_what_the_finger_holds_and_drags_itself() {
        use shared::{InputButton::Left, InputStep::*};
        let mut t = Touch::new(TILE);
        t.finger(0, &[(1000, 50, 20), (1016, 70, 20)]);
        t.log();
        let steps = vec![Move { x: 90.0, y: 20.0 }, Press(Left), Move { x: 95.0, y: 20.0 }, Release(Left)];
        t.wire.app.inject_input(&shared::Inject { surface: "bar".into(), steps }).unwrap();
        assert_eq!(t.log(), "end 70.0 still, start 90.0 still, move 95.0 still, end 95.0 still");
    }

    #[test]
    fn the_injected_pointer_leaving_ends_no_fingers_drag() {
        use shared::InputStep::*;
        let mut t = Touch::new(TILE);
        t.finger(0, &[(1000, 50, 20), (1016, 70, 20)]);
        let steps = vec![Move { x: 90.0, y: 20.0 }, Leave];
        t.wire.app.inject_input(&shared::Inject { surface: "bar".into(), steps }).unwrap();
        assert_eq!(t.log(), "start 50.0 still, move 70.0 fast");
        t.up(1020, 0);
        assert_eq!(t.log(), "end 70.0 fast");
    }

    #[test]
    fn a_press_of_the_other_device_neither_ends_nor_replaces_a_drag_out() {
        for finger_drags in [true, false] {
            let mut t = Touch::new(TILE);
            t.lua::<()>("out = true");
            let mouse = t.mouse();
            let by_finger = |t: &mut Touch| t.finger(0, &[(1000, 50, 20), (1016, 70, 20)]);
            let by_mouse = |t: &mut Touch| {
                t.click(mouse, true);
                t.event(mouse, 2, &[1040, 70 * 256, 20 * 256]);
                t.event(mouse, 5, &[]);
            };
            let started = |t: &mut Touch| {
                t.wire.roundtrip();
                t.wire.requests(t.wire.device(), 0)
            };
            if finger_drags {
                by_finger(&mut t)
            } else {
                by_mouse(&mut t)
            }
            let first = started(&mut t);
            assert_eq!(first.len(), 1);
            if finger_drags {
                by_mouse(&mut t);
                t.click(mouse, false);
            } else {
                by_finger(&mut t);
                t.up(1050, 0);
            }
            assert!(t.wire.app.transfer.drag_out.is_some(), "finger drags: {finger_drags}");
            assert_eq!(started(&mut t), first);
            if finger_drags {
                t.finger(0, &[(2000, 50, 20)])
            } else {
                t.click(mouse, true)
            }
            assert!(t.wire.app.transfer.drag_out.is_none(), "its own next press says it is over");
        }
    }

    #[test]
    fn asking_for_the_lock_drops_a_finger_that_waits_or_holds() {
        let config = SHELL.replace("return panel", "return { panel")
            + r#", lock { id = "lock", child = textfield { secure_submit = { capability = "lock", action = "authenticate" } } } }"#;
        for held in [false, true] {
            let mut t = Touch::new(&config);
            t.finger(0, &[(1000, 50, 20)]);
            let due = t.wire.app.next_finger_deadline().unwrap();
            if held {
                t.wire.app.wake_finger(due);
                t.log();
            }
            let qh = t.wire.app.queue_handle.clone();
            t.wire.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
            t.wire.app.wake_finger(due);
            t.up(1700, 0);
            assert_eq!(t.log(), if held { "button end 50 20 still" } else { "" });
        }
    }

    #[test]
    fn a_list_that_goes_under_the_finger_keeps_its_offset() {
        let mut t = Touch::new(
            r#"s, shown = scroll("s"), state("shown", true)
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 100, child = column {
                children = shown:map(function(on) return on and { column { width = 200, height = 100, scroll = s,
                    children = { rect { width = 200, height = 400 } } } } or {} end) } }"#,
        );
        t.finger(0, &[(1000, 50, 90), (1016, 50, 70)]);
        assert_eq!(t.offset(), 12.0);
        t.lua::<()>("shown:set(false)");
        t.wire.app.client.re_resolve_if_dirty();
        for time in [1032, 1048] {
            t.send(2, &[time, 0, 50 * 256, (1048 - time) * 256]);
            t.frame();
        }
        assert_eq!(t.offset(), 12.0);
    }

    #[test]
    fn a_finger_drags_out_with_its_down_serial_and_its_lift_waits_for_the_receiver() {
        let (mut t, menu) = opened();
        let drag = |t: &mut Touch, menu, time| {
            t.finger_on(menu, 0, &[(time, 50, 20), (time + 10, 50, 28)]);
            assert_eq!(t.log(), "", "8 px is no drag yet");
            for y in [29, 35, 39] {
                t.send(2, &[time + y, 0, 50 * 256, y * 256]);
                t.frame();
            }
            assert_eq!(t.log(), "out", "motion a compositor still sends is no refusal");
        };
        drag(&mut t, menu, 1000);
        t.finger(1, &[(1045, 150, 50)]);
        t.up(1050, 1);
        assert_eq!((t.log().as_str(), t.wire.app.drag_out_deadline()), ("", None), "another finger's");
        t.up(1060, 0);
        t.wire.app.expire_drag_out(Instant::now());
        assert_eq!(t.log(), "", "Hyprland's receiver has yet to read the drop");
        let source = *t.wire.requests(t.wire.device(), 0).last().unwrap();
        t.event(source, 3, &[]); // dnd_drop_performed
        t.event(source, 4, &[]); // dnd_finished
        assert_eq!(t.log(), "dismissed, dropped");
        let (mut t, menu) = opened();
        drag(&mut t, menu, 2000);
        t.up(2060, 0);
        t.wire.app.expire_drag_out(t.wire.app.drag_out_deadline().expect("niri refused it in silence"));
        assert!(t.log().ends_with("cancelled"));
    }

    #[test]
    fn a_tap_on_a_lock_surfaces_submit_button_sends_the_secret_and_lua_hears_only_the_tap() {
        let mut t = Touch::new(
            r#"log = {}
            local function put(...) log[#log + 1] = table.concat({ ... }, " ") end
            return {
                panel { id = "bar", layer = "top", output = "TEST", child = rect {} },
                lock { id = "lock", child = column { width = 200, children = {
                    textfield { width = 200, height = 50, secure_submit = { capability = "lock", action = "authenticate" },
                        on_press = function() put("field") end, on_click = function() put("field") end },
                    rect { width = 200, height = 50, submits_secure = true, on_click = function(_, button) put("click", button) end,
                        on_drag_out = function() put("out") return { text = "t" } end },
                } } },
            }"#,
        );
        let (tx, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let qh = t.wire.app.queue_handle.clone();
        t.wire.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
        let lock = t.wire.app.surfaces.iter().position(|surface| surface.surface_id == "lock@TEST").unwrap();
        t.wire.app.map_on_configure(lock);
        t.wire.app.set_surface_size(lock, (200, 100));
        t.wire.app.client.re_resolve_if_dirty();
        t.wire.app.outbound_tx = tx;
        t.wire.app.focus.keyboard = Some("lock@TEST".into());
        t.finger_on(lock, 0, &[(1000, 50, 20)]);
        t.up(1600, 0);
        assert_eq!(t.log(), "", "neither a tap nor a hold on the field reaches Lua");
        assert!(t.wire.app.focus.secure.is_some(), "the tap armed the field");
        for text in ["p", "w"] {
            let key = KeyEvent { time: 0, raw_code: 0, keysym: Keysym::a, utf8: Some(text.into()) };
            t.wire.app.apply_key(&key, false, None);
        }
        t.finger_on(lock, 0, &[(2000, 50, 70), (2010, 70, 70)]);
        t.up(2020, 0);
        assert_eq!(t.log(), "", "nothing is dragged off a locked screen");
        t.finger_on(lock, 0, &[(3000, 50, 70)]);
        t.up(3020, 0);
        assert_eq!(t.log(), "click left");
        assert!(matches!(sent.try_recv(), Ok(RendererFrame::SecureSubmit(submit)) if submit.secret == b"pw"));
    }
}
