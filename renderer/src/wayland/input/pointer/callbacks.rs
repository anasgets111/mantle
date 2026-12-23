//! Marshalling for the pointer's Lua callbacks: `on_click`, `on_press`, `on_drag` and `on_hover`.

use super::*;

/// The node-local `{ x, y }` table `on_drag` and `on_click` pass.
pub(super) fn local_pointer_table(lua: &Lua, local: crate::geometry::LogicalPoint) -> mlua::Result<mlua::Table> {
    let pointer = lua.create_table()?;
    pointer.set("x", local.x)?;
    pointer.set("y", local.y)?;
    Ok(pointer)
}

/// Call `on_click` with its node rect in surface logical coordinates (ADR-0050 decision 3), the
/// button, and `position` as a node-local pointer like `on_drag`'s. The rect round-trips to popup
/// `anchor_rect` through Lua. Error labels distinguish building the engine's argument from a
/// raised config handler.
pub(in crate::wayland::input) fn call_on_click(
    lua: &Lua,
    on_click: &Function,
    rect: LogicalRect,
    button: &str,
    local: crate::geometry::LogicalPoint,
    modifiers: [bool; 4],
) -> Result<(), (&'static str, mlua::Error)> {
    let argument = rect_table(lua, rect).map_err(|e| ("could not build on_click's rect argument", e))?;
    let pointer = local_pointer_table(lua, local).map_err(|e| ("could not build on_click's pointer argument", e))?;
    let modifiers =
        modifiers_table(lua, modifiers).map_err(|e| ("could not build on_click's modifiers argument", e))?;
    on_click.call::<()>((argument, button, pointer, modifiers)).map_err(|e| ("on_click raised, ignoring it", e))
}

/// Call `on_press` like `on_click`: rect, button name and node-local pointer.
pub(super) fn call_on_press(
    lua: &Lua,
    on_press: &Function,
    target: &PressTarget,
    button: &str,
    modifiers: [bool; 4],
) -> Result<(), (&'static str, mlua::Error)> {
    let rect = rect_table(lua, target.rect).map_err(|e| ("could not build on_press's rect argument", e))?;
    let pointer =
        local_pointer_table(lua, target.at).map_err(|e| ("could not build on_press's pointer argument", e))?;
    let modifiers =
        modifiers_table(lua, modifiers).map_err(|e| ("could not build on_press's modifiers argument", e))?;
    on_press.call::<()>((rect, button, pointer, modifiers)).map_err(|e| ("on_press raised, ignoring it", e))
}

/// Call `on_drag` with the rect, pointer in node-local coordinates, gesture phase (ADR-0116
/// decision 1), modifiers and surface-logical velocity in px/s. Local coordinates avoid repeated
/// subtraction in handlers; unclamped coordinates let each config apply its own `min`/`max`.
pub(super) fn call_on_drag(
    lua: &Lua,
    on_drag: &Function,
    rect: LogicalRect,
    local: crate::geometry::LogicalPoint,
    phase: DragPhase,
    modifiers: [bool; 4],
    (vx, vy): (f64, f64),
) -> Result<(), (&'static str, mlua::Error)> {
    let rect_argument = rect_table(lua, rect).map_err(|e| ("could not build on_drag's rect argument", e))?;
    let pointer = local_pointer_table(lua, local).map_err(|e| ("could not build on_drag's pointer argument", e))?;
    let modifiers = modifiers_table(lua, modifiers).map_err(|e| ("could not build on_drag's modifiers argument", e))?;
    let velocity = local_pointer_table(lua, crate::geometry::LogicalPoint { x: vx as f32, y: vy as f32 })
        .map_err(|e| ("could not build on_drag's velocity argument", e))?;
    on_drag
        .call::<()>((rect_argument, pointer, phase.name(), modifiers, velocity))
        .map_err(|e| ("on_drag raised, ignoring it", e))
}

#[cfg(test)]
mod tests {
    use super::super::tests::pt;
    use super::*;
    use mlua::Table;

    #[test]
    fn on_drag_is_handed_the_pointer_in_the_nodes_own_coordinates() {
        let lua = Lua::new();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = std::rc::Rc::clone(&seen);
        let handler = lua
            .create_function(move |_, (rect, pointer, phase, _, velocity): (Table, Table, String, Table, Table)| {
                sink.borrow_mut().push((
                    rect.get::<f32>("width").unwrap(),
                    pointer.get::<f32>("x").unwrap(),
                    pointer.get::<f32>("y").unwrap(),
                    phase,
                    (velocity.get::<f32>("x").unwrap(), velocity.get::<f32>("y").unwrap()),
                ));
                Ok(())
            })
            .unwrap();
        let rect = LogicalRect { x: 10.0, y: 4.0, width: 40.0, height: 24.0 };
        call_on_drag(&lua, &handler, rect, pt(20.0, 6.0), DragPhase::Start, [false; 4], (0.0, 0.0)).unwrap();
        // Past the right edge: unclamped, so the config's own clamp is what pins the slider.
        call_on_drag(&lua, &handler, rect, pt(50.0, 6.0), DragPhase::End, [false; 4], (1200.0, -40.0)).unwrap();
        let start = (40.0, 20.0, 6.0, "start".to_string(), (0.0, 0.0));
        assert_eq!(*seen.borrow(), vec![start, (40.0, 50.0, 6.0, "end".to_string(), (1200.0, -40.0))]);
    }

    #[test]
    fn on_click_takes_the_button_name_as_a_second_argument_beside_the_rect() {
        // Second argument, not a fifth field on the rect table: every handler written against the
        // one-argument form keeps working, since Lua drops arguments a function does not declare.
        let lua = Lua::new();
        let seen: Function = lua
            .load(r#"seen = {} return function(rect, button, pointer) seen.x, seen.y, seen.w, seen.h, seen.button, seen.px, seen.py = rect.x, rect.y, rect.width, rect.height, button, pointer.x, pointer.y end"#)
            .eval()
            .unwrap();
        call_on_click(
            &lua,
            &seen,
            LogicalRect { x: 12.0, y: 4.0, width: 40.0, height: 24.0 },
            "right",
            pt(8.0, 6.0),
            [false; 4],
        )
        .unwrap();

        let recorded: Table = lua.globals().get("seen").unwrap();
        assert_eq!(recorded.get::<f32>("x").unwrap(), 12.0);
        assert_eq!(recorded.get::<f32>("y").unwrap(), 4.0);
        assert_eq!(recorded.get::<f32>("w").unwrap(), 40.0);
        assert_eq!(recorded.get::<f32>("h").unwrap(), 24.0);
        assert_eq!(recorded.get::<String>("button").unwrap(), "right");
        assert_eq!((recorded.get::<f32>("px").unwrap(), recorded.get::<f32>("py").unwrap()), (8.0, 6.0), "node-local");

        // ADR-0050 decision 3's worked example, which every config in the tree uses: a one-argument handler.
        let anchor: Function = lua.load(r#"return function(rect) anchor = rect end"#).eval().unwrap();
        let rect = LogicalRect { x: 40.0, y: 0.0, width: 86.0, height: 24.0 };
        call_on_click(&lua, &anchor, rect, "left", pt(1.0, 1.0), [false; 4]).unwrap();
        let anchor: Table = lua.globals().get("anchor").unwrap();
        assert_eq!((anchor.get::<f32>("x").unwrap(), anchor.get::<f32>("height").unwrap()), (40.0, 24.0));
    }
}
