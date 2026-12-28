use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use mlua::{Lua, Value};
use shared::debug;

use super::{ResolvedNode, Scene};
use crate::geometry::LogicalRect;
use crate::layout::node;
use crate::lua::signal::CellId;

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

/// Every shown `geometry` cell in a subtree with its node's absolute rect, the last node of a name winning.
type ShownRects = HashMap<CellId, (Rc<RefCell<Value>>, LogicalRect)>;

fn collect_shown(node: &ResolvedNode, origin_x: f32, origin_y: f32, shown: &mut ShownRects) {
    if !node.in_flow() {
        return;
    }
    let rect = node.at(origin_x, origin_y);
    if let Some((id, cell)) = node::signal_at(&node.properties, "geometry").and_then(|signal| signal.geometry_cell()) {
        shown.insert(id, (cell, rect));
    }
    for child in &node.children {
        collect_shown(child, rect.x, rect.y, shown);
    }
}

/// Writes `rect` into one `geometry` cell if it differs, noting the write as [`Scene::publish_geometry`] says.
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
    /// Writes each visible `geometry(name)` node's absolute rect in instance `key`'s `tree` into its
    /// signal (ADR-0147), the same space `hover_writes` reports, and returns the cells it speaks for:
    /// a name an earlier instance shows is that one's. No dirty flag: a pass write that changed a rect
    /// notes it for `RendererClient` to turn into one follow-up pass, and a `quiet` tick write notes
    /// nothing, so no frame ever schedules a pass. Hidden nodes keep their last rect, the way a hidden
    /// subtree keeps everything else.
    pub(super) fn publish_geometry(
        &self,
        key: &str,
        tree: &ResolvedNode,
        lua: &Lua,
        quiet: bool,
        mut undo: Option<&mut Vec<GeometryWrite>>,
    ) -> mlua::Result<Vec<CellId>> {
        let mut shown = ShownRects::new();
        collect_shown(tree, 0.0, 0.0, &mut shown);
        // Only a pass can make a name shared, so a frame walks other trees just when one already is.
        let shared = undo.is_some() || self.geometry_shared;
        for earlier in self.order.iter().take_while(|id| shared && *id != key) {
            if shown.is_empty() {
                break;
            }
            let mut taken = ShownRects::new();
            self.surfaces.get(earlier).into_iter().for_each(|tree| collect_shown(tree, 0.0, 0.0, &mut taken));
            shown.retain(|id, _| !taken.contains_key(id));
        }
        for (id, (cell, rect)) in &shown {
            write_rect(lua, *id, Rc::clone(cell), *rect, quiet, undo.as_deref_mut())?;
        }
        Ok(shown.into_keys().collect())
    }

    /// Hands each `geometry` name to the first instance that still shows it, which this pass may not
    /// have visited, and writes zero, the value before the first layout, to each that no retained
    /// node binds any more, owing the readers a pass. A name bound only by hidden nodes keeps its
    /// last rect; a removed node is gone even while its `exit` plays. Runs on committed trees only,
    /// so nothing here rolls back.
    pub(super) fn settle_geometry(&mut self, lua: &Lua) {
        let cells = crate::lua::signal::geometry_cells(lua);
        if cells.is_empty() {
            return;
        }
        let (mut bound, mut first) = (HashSet::new(), ShownRects::new());
        self.geometry_shared = false;
        for tree in self.order.iter().filter_map(|id| self.surfaces.get(id)) {
            collect_bound(tree, &mut bound);
            let mut shown = ShownRects::new();
            collect_shown(tree, 0.0, 0.0, &mut shown);
            for (id, found) in shown {
                self.geometry_shared |= first.contains_key(&id);
                first.entry(id).or_insert(found);
            }
        }
        for (id, cell) in cells {
            let rect = match first.get(&id) {
                Some((_, rect)) => *rect,
                None if bound.contains(&id) => continue,
                None => LogicalRect::default(),
            };
            if let Err(err) = write_rect(lua, id, cell, rect, false, None) {
                debug!("settling a geometry signal failed: {err}");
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
    use crate::layout::scene::tests::{apply_at, full, instance_at, surface_from};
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

    /// RIGHT comes first, so the rule is creation order and not the instance ids'.
    #[test]
    fn the_first_shown_instance_of_a_shared_name_wins_until_it_hides_or_goes() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"g = geometry("card")
            shown, wide, other = state("shown", true), state("wide", 30), state("other", 40)
            return panel { id = "bar", child = function(output)
                local first = output == "RIGHT"
                return rect { width = first and wide or other, height = 20, geometry = g,
                    visible = first and shown or true, animate = { width = 100 } }
            end }"#,
        );
        let at = |output: &str| SurfaceInstance {
            instance_id: format!("bar@{output}"),
            output: output.to_string(),
            ..instance_at(&surface, full())
        };
        let (first, second) = (at("RIGHT"), at("LEFT"));
        let both = [first.clone(), second.clone()];
        let read = |lua: &Lua| {
            let width: f32 = lua.load("return g:get().width").eval().unwrap();
            (width, !crate::lua::signal::take_layout_changed(lua).is_empty())
        };
        let pass = |scene: &mut Scene, instances: &[SurfaceInstance]| {
            scene.apply(std::slice::from_ref(&surface), instances, &shaping, &lua).unwrap();
            read(&lua)
        };
        assert_eq!(pass(&mut scene, &both), (30.0, true));
        assert_eq!(pass(&mut scene, &both), (30.0, false), "nothing moved");
        assert_eq!(pass(&mut scene, std::slice::from_ref(&second)), (30.0, false), "a pass over the second alone");

        lua.load("wide:set(80) other:set(50)").exec().unwrap();
        pass(&mut scene, &both);
        let done = Instant::now() + Duration::from_secs(1);
        assert_eq!(scene.tick([&second], &shaping, &lua, done).len(), 1);
        assert_eq!(read(&lua), (30.0, false), "the second instance's tween is not this name's");
        assert_eq!(scene.tick(&both, &shaping, &lua, done).len(), 1);
        assert_eq!(read(&lua), (80.0, true), "the first instance's tween settled");

        lua.load("shown:set(false)").exec().unwrap();
        assert_eq!(pass(&mut scene, std::slice::from_ref(&first)), (50.0, true), "hidden, it hands the name over");
        lua.load("shown:set(true)").exec().unwrap();
        assert_eq!(pass(&mut scene, std::slice::from_ref(&first)), (80.0, true));
        scene.forget("bar@RIGHT", &lua);
        assert_eq!(read(&lua), (50.0, true), "its output unplugged");
        scene.set_order(&both);
        assert_eq!(pass(&mut scene, &both), (80.0, true), "plugged back in ahead of the other");
    }
}
