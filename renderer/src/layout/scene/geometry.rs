use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use mlua::{Lua, Value};
use shared::debug;

use super::{ResolvedNode, Scene};
use crate::layout::node;
use crate::lua::signal::CellId;
use crate::text::snap::LogicalRect;

/// Prior state of one `geometry(name)` cell modified during a speculative pass, for rollback.
pub(super) struct GeometryWrite {
    id: CellId,
    cell: Rc<RefCell<Value>>,
    prev_value: Value,
    prev_stamp: Option<u64>,
}

/// Restores `geometry` cells written from `log[from..]` in reverse order, along with their prior
/// write stamps, returning the restored cell ids.
pub(super) fn rollback_geometry(log: &mut Vec<GeometryWrite>, from: usize) -> Vec<CellId> {
    let mut rolled = Vec::with_capacity(log.len().saturating_sub(from));
    let mut stamps = Vec::with_capacity(log.len().saturating_sub(from));
    while log.len() > from {
        let entry = log.pop().expect("len checked above");
        *entry.cell.borrow_mut() = entry.prev_value;
        rolled.push(entry.id);
        stamps.push((entry.id, entry.prev_stamp));
    }
    if !stamps.is_empty() {
        crate::lua::signal::restore_write_stamps(stamps);
    }
    rolled
}

/// Writes every visible `geometry(name)` node's absolute rect into its signal (ADR-0147), the same
/// space `hover_writes` reports. No dirty flag: a pass write that changed a rect notes it for
/// `RendererClient` to turn into one follow-up pass, and a `quiet` tick write notes nothing, so no
/// frame ever schedules a pass. Hidden nodes keep their last rect, the way a hidden subtree keeps
/// everything else.
pub(super) fn publish_geometry(
    node: &ResolvedNode,
    origin_x: f32,
    origin_y: f32,
    lua: &Lua,
    quiet: bool,
    mut undo: Option<&mut Vec<GeometryWrite>>,
) -> mlua::Result<()> {
    if !node.in_flow() {
        return Ok(());
    }
    let rect = node.at(origin_x, origin_y);
    if let Some((id, cell)) = node::signal_at(&node.properties, "geometry").and_then(|signal| signal.geometry_cell()) {
        write_rect(lua, id, cell, rect, quiet, undo.as_deref_mut())?;
    }
    for child in &node.children {
        publish_geometry(child, rect.x, rect.y, lua, quiet, undo.as_deref_mut())?;
    }
    Ok(())
}

/// Writes `rect` into one `geometry` cell if it differs, noting the write as `publish_geometry` says.
fn write_rect(
    lua: &Lua,
    id: CellId,
    cell: Rc<RefCell<Value>>,
    rect: LogicalRect,
    quiet: bool,
    undo: Option<&mut Vec<GeometryWrite>>,
) -> mlua::Result<()> {
    const KEYS: [&str; 4] = ["x", "y", "width", "height"];
    let fresh = [rect.x, rect.y, rect.width, rect.height];
    let same = match &*cell.borrow() {
        Value::Table(old) => KEYS.into_iter().zip(fresh).all(|(key, v)| old.get::<f32>(key).ok() == Some(v)),
        _ => false,
    };
    if same {
        return Ok(());
    }
    let prev_value = cell.replace(Value::Table(crate::lua::marshal::rect_table(lua, rect)?));
    let prev_stamp = crate::lua::signal::note_write(id);
    if let Some(log) = undo {
        log.push(GeometryWrite { id, cell, prev_value, prev_stamp });
    }
    if !quiet {
        crate::lua::signal::note_layout_changed(lua, id);
    }
    Ok(())
}

impl Scene {
    /// Writes zero, the value before the first layout, to each `geometry` name no retained node
    /// binds any more, owing its readers a pass. A hidden node still binds its cell and keeps its
    /// last rect; a removed one is gone even while its `exit` plays. Runs on committed trees only,
    /// so nothing here rolls back.
    pub(super) fn zero_unbound_geometry(&self, lua: &Lua) {
        let cells = crate::lua::signal::geometry_cells(lua);
        if cells.is_empty() {
            return;
        }
        let mut bound = HashSet::new();
        for tree in self.surfaces.values() {
            collect_bound(tree, &mut bound);
        }
        for (id, cell) in cells {
            if !bound.contains(&id)
                && let Err(err) = write_rect(lua, id, cell, LogicalRect::default(), false, None)
            {
                debug!("zeroing a removed node's geometry failed: {err}");
            }
        }
    }
}

/// Every `geometry` cell `node` and its subtree bind. A hidden node binds; a leaving one is gone.
fn collect_bound(node: &ResolvedNode, bound: &mut HashSet<CellId>) {
    if node.leaving {
        return;
    }
    if let Some((id, _)) = node::signal_at(&node.properties, "geometry").and_then(|signal| signal.geometry_cell()) {
        bound.insert(id);
    }
    for child in &node.children {
        collect_bound(child, bound);
    }
}

#[cfg(test)]
mod tests {
    use crate::layout::scene::tests::{apply_at, full, surface_from};
    use crate::layout::scene::*;

    #[test]
    fn a_geometry_signal_reads_the_nodes_absolute_rect_after_the_pass_without_dirtying_it() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"g = geometry("card")
            return panel { id = "bar", child = column { padding = { left = 10, top = 5 }, children = {
                rect { width = 30, height = 20, geometry = g } } } }"#,
        );
        let dirty = crate::lua::signal::DirtyFlag::new();
        crate::lua::signal::register(&lua, dirty.clone()).unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let (x, y, h): (f32, f32, f32) = lua.load("local r = g:get() return r.x, r.y, r.height").eval().unwrap();
        assert_eq!((x, y, h), (10.0, 5.0, 20.0));
        assert!(!dirty.take(), "the pass itself does not dirty; the client decides on one follow-up");
        assert!(!crate::lua::signal::take_layout_changed(&lua).is_empty(), "the first measurement is a change");
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!(crate::lua::signal::take_layout_changed(&lua).is_empty(), "an unchanged rect notes nothing");
        let err = lua.load("g:set(1)").exec().unwrap_err().to_string();
        assert!(err.contains("a geometry"), "{err}");
    }

    /// A hidden node keeps its last rect; a removed one reads zero again and owes its readers a pass.
    #[test]
    fn a_removed_nodes_geometry_returns_to_zero_and_a_hidden_one_keeps_its_rect() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"g = geometry("card")
            shown, mounted = state("shown", true), state("mounted", true)
            local card = rect { width = 30, height = 20, visible = shown, geometry = g,
                animate = { exit = { duration = 100, opacity = 0 } } }
            return panel { id = "bar", child = column { padding = { left = 10 },
                children = mounted:map(function(m) return m and { card } or {} end) } }"#,
        );
        let pass = |scene: &mut Scene| {
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            let rect: (f32, f32, f32, f32) =
                lua.load("local r = g:get() return r.x, r.y, r.width, r.height").eval().unwrap();
            (rect, !crate::lua::signal::take_layout_changed(&lua).is_empty())
        };
        assert_eq!(pass(&mut scene), ((10.0, 0.0, 30.0, 20.0), true));
        lua.load("shown:set(false)").exec().unwrap();
        assert_eq!(pass(&mut scene), ((10.0, 0.0, 30.0, 20.0), false), "hidden keeps its last rect");
        lua.load("shown:set(true)").exec().unwrap();
        pass(&mut scene);
        lua.load("mounted:set(false)").exec().unwrap();
        assert_eq!(pass(&mut scene), ((0.0, 0.0, 0.0, 0.0), true), "removed reads zero mid-exit, owing a pass");
        assert!(!pass(&mut scene).1, "zero is written once");
        lua.load("mounted:set(true)").exec().unwrap();
        assert_eq!(pass(&mut scene).0, (10.0, 0.0, 30.0, 20.0));
        scene.forget("bar@TEST", &lua);
        let width: f32 = lua.load("return g:get().width").eval().unwrap();
        assert_eq!(width, 0.0, "a forgotten surface's node is removed too");
    }
}
