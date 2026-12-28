//! Which `hover` signals a pointer position turns on, and which it turns off (ADR-0062), and
//! the same subtree answer for `focused` signals and keyboard control focus.
//!
//! Decides what a hover means, and tells the config, without a live `wl_pointer` or `wl_surface`.

use mlua::{Function, Lua};
use shared::warn;

use super::hit;
use super::node::fields::common;
use super::scene::{NodeId, ResolvedNode};
use crate::geometry::LogicalRect;
use crate::lua::signal::Signal;

/// One node's answer: its hover signal, whether the pointer is on it, and where it is.
///
/// `rect` is `Some` only when `hovered`, and it is the node's *absolute* rect in its surface's
/// logical coordinates -- the same space `on_click` hands a config (ADR-0050 decision 3), so a
/// tooltip `popup` binding `anchor_rect` to it lands over the node the way a dropdown lands over
/// the node that opened it. Leaving it `None` on the way out is deliberate: the rect signal keeps
/// the last place the pointer was, so `anchor_rect` stays a valid non-zero rect (a zero one is
/// refused) while the popup is closing.
pub struct HoverWrite {
    pub signal: Signal,
    pub hovered: bool,
    pub rect: Option<LogicalRect>,
    /// The node's `on_hover`, to be called on the crossing this write reports and not on every
    /// motion event inside the node (ADR-0095). Rides on the same write as the signal because the
    /// signal also carries the pointer's previous answer: a callback has no memory of its own.
    pub on_hover: Option<Function>,
}

/// Every `hover` signal declared anywhere in `tree`, paired with whether the pointer is on its
/// node. `previous` is what the last call left hovered, with the handler of its node.
///
/// `path` is the [`hit::hit_path`] the cursor was chosen from, empty when the pointer is not in this
/// surface at all -- a `wl_pointer` `Leave`, or a surface the pointer never entered -- which turns
/// every hover in the tree off.
///
/// **The whole tree, not the hit path.** Returning only the nodes under the pointer would say what
/// to turn on and nothing about what to turn off, and the node being left is exactly the one whose
/// tooltip has to close. Invisible nodes are walked for the same reason: a node that went invisible
/// while the pointer was inside it still owns a signal reading true.
///
/// **On the path, not the innermost node** (ADR-0062 decision 5). [`hit::hit_path`] already
/// applies the three rules that matter -- containment gates descent, the topmost child wins, a node
/// that is not visible is not entered -- so a `pill` wrapping a clickable `rect` wrapping a `text` reports
/// all three as hovered, which is what a config binding the pill's own signal needs.
///
/// Two nodes may name one signal: a config saying two boxes are one hover region. It gets one write,
/// hovered if any of them is, with the rect and handler of the last declared one under the pointer,
/// or with the handler of the node just left. A node without a handler borrows another's, so one
/// handler hears both edges of the region.
pub fn hover_writes(
    tree: &ResolvedNode,
    path: &[&ResolvedNode],
    previous: &[(Signal, Option<Function>)],
) -> Vec<HoverWrite> {
    let mut writes = Vec::new();
    collect(tree, path, previous, &mut writes);
    writes
}

/// Reconciles previously active `(signal, on_hover)` pairs against `tree` at `path`.
///
/// Signals from `previous` missing from `tree` (or all of them when `tree` is `None`) emit a
/// `hovered = false` write with `rect = None` before [`hover_writes`], keeping last hover rects
/// intact.
pub fn reconcile_hover_writes(
    previous: &[(Signal, Option<Function>)],
    tree: Option<&ResolvedNode>,
    path: &[&ResolvedNode],
) -> Vec<HoverWrite> {
    let current = tree.map(|tree| hover_writes(tree, path, previous)).unwrap_or_default();
    let mut writes = Vec::with_capacity(previous.len() + current.len());
    for (signal, on_hover) in previous {
        let Some(id) = signal.cell_id() else { continue };
        if !current.iter().any(|write| write.signal.cell_id() == Some(id)) {
            writes.push(HoverWrite { signal: signal.clone(), hovered: false, rect: None, on_hover: on_hover.clone() });
        }
    }
    writes.extend(current);
    writes
}

/// [`hover_writes`] at `point`, `None` off the surface.
#[cfg(test)]
pub fn hover_writes_at(tree: &ResolvedNode, point: Option<crate::geometry::LogicalPoint>) -> Vec<HoverWrite> {
    hover_writes(tree, &point.map(|point| hit::hit_path(tree, point)).unwrap_or_default(), &[])
}

/// Pushes `node`'s hover signal, if any, then recurses. Every node is visited so a hover can turn
/// off after the pointer leaves or the node becomes invisible.
fn collect(
    node: &ResolvedNode,
    path: &[&ResolvedNode],
    previous: &[(Signal, Option<Function>)],
    writes: &mut Vec<HoverWrite>,
) {
    // ADR-0062 decision 3: the Wayland writer does not turn a non-hover value into a config error.
    if let Some(signal) = common::hover.read(&node.properties).ok().flatten() {
        // Both references index the same tree. The path is bounded by `scene::MAX_TREE_DEPTH`, so
        // this scan is at most 64 comparisons.
        let depth = path.iter().position(|on_path| std::ptr::eq(*on_path, node));
        // The prefix turns this parent-relative rect into an absolute one (ADR-0050 decision 3).
        let rect = depth.and_then(|depth| hit::absolute_rect(&path[..=depth]));
        let on_hover = common::on_hover.read(&node.properties).ok().flatten();
        let id = signal.cell_id();
        let write = HoverWrite { signal, hovered: depth.is_some(), rect, on_hover };
        match writes.iter_mut().find(|held| id.is_some() && held.signal.cell_id() == id) {
            None => writes.push(write),
            Some(held) => {
                let left = || previous.iter().any(|(signal, f)| signal.cell_id() == id && *f == write.on_hover);
                let replaces = write.hovered || !held.hovered && left();
                let mut other = write;
                if replaces {
                    std::mem::swap(held, &mut other);
                }
                held.on_hover = held.on_hover.take().or(other.on_hover);
            }
        }
    }
    for child in &node.children {
        collect(child, path, previous, writes);
    }
}

/// Every signal `bound` finds in `tree` (a node's `focused` or `focus_visible`), paired with whether
/// `focus` is its node or inside it. Walks the whole tree like [`hover_writes`], so a node that lost
/// focus is turned off.
pub fn focused_writes(
    tree: &ResolvedNode,
    focus: Option<NodeId>,
    bound: fn(&ResolvedNode) -> Option<Signal>,
) -> Vec<(Signal, bool)> {
    fn collect(
        node: &ResolvedNode,
        focus: Option<NodeId>,
        bound: fn(&ResolvedNode) -> Option<Signal>,
        writes: &mut Vec<(Signal, bool)>,
    ) -> bool {
        let slot = bound(node).map(|signal| {
            writes.push((signal, false));
            writes.len() - 1
        });
        let mut within = focus == Some(node.id);
        for child in &node.children {
            within |= collect(child, focus, bound, writes);
        }
        if let Some(slot) = slot {
            writes[slot].1 = within;
        }
        within
    }
    let mut writes = Vec::new();
    collect(tree, focus, bound, &mut writes);
    writes
}

/// Every `pointer` signal in `tree`, paired with where `point` is on its node (the node's
/// untransformed top-left corner as origin) while the node is on `path`, else `None`. Walks the whole
/// tree like [`hover_writes`], so a node the pointer left is turned off.
pub fn pointer_writes(
    tree: &ResolvedNode,
    path: &[&ResolvedNode],
    point: Option<crate::geometry::LogicalPoint>,
) -> Vec<(Signal, Option<crate::geometry::LogicalPoint>)> {
    fn collect(
        node: &ResolvedNode,
        path: &[&ResolvedNode],
        point: Option<crate::geometry::LogicalPoint>,
        writes: &mut Vec<(Signal, Option<crate::geometry::LogicalPoint>)>,
    ) {
        if let Some(signal) = common::pointer.read(&node.properties).ok().flatten() {
            let depth = path.iter().position(|on_path| std::ptr::eq(*on_path, node));
            let local = depth.zip(point).and_then(|(depth, point)| hit::node_local(&path[..=depth], point));
            writes.push((signal, local));
        }
        for child in &node.children {
            collect(child, path, point, writes);
        }
    }
    let mut writes = Vec::new();
    collect(tree, path, point, &mut writes);
    writes
}

/// Writes one node's hover answer: the boolean, the rect it was crossed at, then its `on_hover`.
///
/// The rect precedes the callback because a handler is documented to read `hover_rect(name)` for
/// the crossing it was called for; writing it after would hand a per-item tooltip the rect of the
/// item left behind, or the startup placeholder on a first hover.
pub(crate) fn apply_hover_write(lua: &Lua, write: HoverWrite, fires_on_hover: bool, surface_id: &str) {
    // Non-hover signals stay untouched, so `hover = mantle.network` cannot overwrite a
    // capability snapshot (ADR-0062 decision 2).
    let Some(handle) = write.signal.hover_handle() else {
        return;
    };
    // Rects are edge-only, not merely an optimization: mlua table equality is identity, so
    // a fresh equal table would undo decision 4 on every motion.
    if handle.set_changed(mlua::Value::Boolean(write.hovered))
        && let Some(rect) = write.rect
        && let Some(rect_handle) = write.signal.hover_rect_handle()
    {
        match crate::lua::marshal::rect_table(lua, rect) {
            Ok(table) => rect_handle.set(mlua::Value::Table(table)),
            // The boolean landed; keep the last tooltip position on table-build failure.
            Err(err) => warn!("{surface_id}: could not build a hover rect: {err}"),
        }
    }
    // Fire only on the pointer's own edges (ADR-0095): device-rate motion could call a handler
    // hundreds of times across one node. Swallow handler errors like `fire_on_click`.
    if fires_on_hover
        && write.signal.pointer_crossed(write.hovered)
        && let Some(on_hover) = &write.on_hover
    {
        crate::lua::location::call_logged(on_hover, write.hovered, format_args!("{surface_id}: on_hover handler"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::LogicalPoint;
    use crate::layout::node::PropMap;
    use crate::lua::signal::DirtyFlag;
    use mlua::Value;

    fn hover_userdata(lua: &Lua) -> Value {
        let (over, _rect) = Signal::new_hover(DirtyFlag::new(), Value::Nil);
        Value::UserData(lua.create_userdata(over).unwrap())
    }

    fn node(rect: (f32, f32, f32, f32), hover: Option<Value>, children: Vec<ResolvedNode>) -> ResolvedNode {
        let mut properties = PropMap::default();
        if let Some(hover) = hover {
            properties.insert("hover", hover);
        }
        ResolvedNode { properties: properties.into(), ..ResolvedNode::test("row", rect, children) }
    }

    fn at(x: f32, y: f32) -> Option<LogicalPoint> {
        Some(LogicalPoint { x, y })
    }

    fn answers(writes: &[HoverWrite]) -> Vec<bool> {
        writes.iter().map(|write| write.hovered).collect()
    }

    #[test]
    fn an_invisible_node_is_still_asked_about_so_its_hover_can_be_turned_off() {
        // The node is walked but never on the hit path, since `hit_path` refuses to enter an
        // invisible node. A tooltip that made its own trigger invisible would otherwise latch on.
        let lua = Lua::new();
        let hover = hover_userdata(&lua);
        let mut tree = node((0.0, 0.0, 100.0, 20.0), Some(hover), vec![]);
        tree.visible = false;

        assert_eq!(answers(&hover_writes_at(&tree, at(10.0, 10.0))), vec![false]);
    }

    #[test]
    fn a_hovered_node_reports_where_it_is_and_a_left_one_reports_nothing() {
        // The rect is what a tooltip's `anchor_rect` binds to, and it has to be absolute: the node
        // below sits at (10, 5) inside a parent that is itself at (4, 2), so a parent-relative rect
        // would put the tooltip over the wrong part of the bar.
        let lua = Lua::new();
        let hover = hover_userdata(&lua);
        let tree = node((4.0, 2.0, 100.0, 20.0), None, vec![node((10.0, 5.0, 30.0, 10.0), Some(hover), vec![])]);

        let writes = hover_writes_at(&tree, at(20.0, 10.0));
        assert!(writes[0].hovered);
        let rect = writes[0].rect.expect("a hovered node reports its rect");
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (14.0, 7.0, 30.0, 10.0));

        // None on the way out, so the rect signal keeps the last place the pointer was and
        // `anchor_rect` stays a valid non-zero rect while the popup closes.
        let leaving = hover_writes_at(&tree, None);
        assert!(!leaving[0].hovered);
        assert!(leaving[0].rect.is_none());
    }

    #[test]
    fn focused_is_true_for_the_focused_node_and_its_ancestors_only() {
        let lua = Lua::new();
        let slot = |properties: &mut ResolvedNode| {
            let ud = lua.create_userdata(Signal::new_focused(DirtyFlag::new())).unwrap();
            std::rc::Rc::make_mut(&mut properties.properties).insert("focused", Value::UserData(ud));
        };
        let mut field = node((0.0, 0.0, 50.0, 20.0), None, vec![]);
        field.id = NodeId::test(1);
        slot(&mut field);
        let mut sibling = node((50.0, 0.0, 50.0, 20.0), None, vec![]);
        sibling.id = NodeId::test(2);
        slot(&mut sibling);
        let mut wrapper = node((0.0, 0.0, 100.0, 20.0), None, vec![field, sibling]);
        slot(&mut wrapper);
        let id = wrapper.children[0].id;
        let answers = |focus| {
            focused_writes(&wrapper, focus, |node| common::focused.read(&node.properties).ok().flatten())
                .into_iter()
                .map(|(_, on)| on)
                .collect::<Vec<_>>()
        };
        assert_eq!(answers(Some(id)), vec![true, true, false], "wrapper, field, sibling");
        assert_eq!(answers(None), vec![false, false, false]);
    }

    #[test]
    fn pointer_is_the_point_from_the_nodes_own_corner_while_it_is_on_the_path_and_none_off_it() {
        let lua = Lua::new();
        let slot = |node: &mut ResolvedNode| {
            let ud = lua.create_userdata(Signal::new_pointer(DirtyFlag::new())).unwrap();
            std::rc::Rc::make_mut(&mut node.properties).insert("pointer", Value::UserData(ud));
        };
        let mut inner = node((10.0, 5.0, 30.0, 10.0), None, vec![]);
        slot(&mut inner);
        let mut sibling = node((60.0, 0.0, 30.0, 20.0), None, vec![]);
        slot(&mut sibling);
        let mut outer = node((20.0, 0.0, 100.0, 20.0), None, vec![inner, sibling]);
        slot(&mut outer);
        let tree = node((0.0, 0.0, 200.0, 20.0), None, vec![outer]);
        let local = |point: Option<LogicalPoint>| {
            let path = point.map(|point| hit::hit_path(&tree, point)).unwrap_or_default();
            pointer_writes(&tree, &path, point).into_iter().map(|(_, at)| at.map(|at| (at.x, at.y))).collect::<Vec<_>>()
        };
        // Declaration order: outer, inner, sibling. Outer sits at x=20, inner at x=30.
        assert_eq!(local(at(35.0, 10.0)), vec![Some((15.0, 10.0)), Some((5.0, 5.0)), None]);
        assert_eq!(local(at(90.0, 10.0)), vec![Some((70.0, 10.0)), None, Some((10.0, 10.0))]);
        assert_eq!(local(None), vec![None, None, None], "a leave turns every one off");
    }

    /// A per-item tooltip reads the hovered item's rect in `on_hover` to place itself, so the
    /// crossing's rect has to be there when the handler runs.
    #[test]
    fn on_hover_reads_the_rect_of_the_crossing_it_was_called_for() {
        let lua = Lua::new();
        let (signal, rect_signal) = Signal::new_hover(DirtyFlag::new(), Value::Boolean(false));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink = std::rc::Rc::clone(&seen);
        let read_rect = rect_signal.clone();
        let on_hover = lua
            .create_function(move |lua, _hovered: bool| {
                let Value::Table(rect) = read_rect.get_value(lua).unwrap() else { panic!("a rect table") };
                *sink.borrow_mut() = Some(rect.get::<f32>("x").unwrap());
                Ok(())
            })
            .unwrap();

        let write = HoverWrite {
            signal,
            hovered: true,
            rect: Some(LogicalRect { x: 140.0, y: 0.0, width: 24.0, height: 24.0 }),
            on_hover: Some(on_hover),
        };
        apply_hover_write(&lua, write, true, "bar");

        assert_eq!(*seen.borrow(), Some(140.0), "the handler saw this crossing, not the one before it");
    }
}
