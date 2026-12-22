use std::rc::Rc;
use std::time::Instant;

use mlua::{Lua, Value};

use super::children::children_kept;
use super::children::{pair_children_by_id_then_position, replaced_in_place, reusable_for, swap_message};
use super::field::FieldDrafts;
use super::finish::finish;
use super::resolve::{Resolved, resolve};
use super::solver::{
    MainAxis, Measure, ParentFlow, hold_leavers, measure_for, new_solver_node, release_solver_nodes,
    set_solver_children, solve, taffy_failed, update_solver_node,
};
use super::tick::{advance_leaving, advanced_dissolve, prepare_retained};
use super::{
    LayoutStyle, LogicalSize, NodeId, PreparedChild, PreparedNode, ResolvedNode, Scene, close, ensure_node_admissible,
    open_span,
};
use crate::layout::node::DroppedValues;
use crate::layout::node::{self, LayoutError, PropMap, SizeMode, fields};
use crate::lua::nodes::VirtualNode;
use crate::lua::signal::{self, ComputedFrame, ScrollRequest};
use crate::text::shaping::ShapingHandle;

/// Resolves only a surface root's `Fill`/`Percent` against available room. `Content` stays `auto`
/// until children are known; descendants use the solver.
fn resolve_non_content(mode: SizeMode, available: f32) -> Option<f32> {
    match mode {
        SizeMode::Content => None,
        SizeMode::Pixels(n) => Some(n),
        SizeMode::Fill => Some(available),
        SizeMode::Percent(p) => Some(available * p),
    }
}

/// The root's size, the solve and the read-back, shared by a pass and a tick.
///
/// Patch the root after the walk: its `Fill`/`Percent` resolve against configured room because it
/// has no parent; descendants take size from the solver.
pub(super) fn solve_instance(
    tree: &mut taffy::TaffyTree<Measure>,
    mut prepared: PreparedNode,
    available: LogicalSize,
    (shaping, drafts, fonts): (&ShapingHandle, &FieldDrafts, (u64, u64)),
    now: Instant,
    subtree_stamp: Option<u64>,
) -> Result<ResolvedNode, LayoutError> {
    let style = &prepared.style;
    let forced = forced_root_size(prepared.allocated_axes, style, available);
    let mut root_style = tree.style(prepared.taffy).map_err(taffy_failed)?.clone();
    root_style.size = taffy::Size {
        width: match forced.0.or_else(|| resolve_non_content(style.width_mode, available.width)) {
            Some(width) => taffy::Dimension::length(width),
            None => taffy::Dimension::auto(),
        },
        height: match forced.1.or_else(|| resolve_non_content(style.height_mode, available.height)) {
            Some(height) => taffy::Dimension::length(height),
            None => taffy::Dimension::auto(),
        },
    };
    // A root's margin is the layer-shell anchor offset; taffy 0.15 would also inset the root by it.
    root_style.margin = taffy::Rect::zero();
    let current = tree.style(prepared.taffy).map_err(taffy_failed)?;
    if (current.size, current.margin) != (root_style.size, root_style.margin) {
        tree.set_style(prepared.taffy, root_style).map_err(taffy_failed)?;
    }
    solve(tree, prepared.taffy, available, (shaping, drafts))?;
    if measure_content_sizes(tree, &mut prepared, now)?.0 {
        solve(tree, prepared.taffy, available, (shaping, drafts))?;
    }
    finish(tree, prepared, (shaping, drafts, fonts), now, subtree_stamp).map(|(node, _)| node)
}

/// A content-sized `width` or `height` with an `animate` entry has no target until it is solved.
/// Eases it from the size on screen to the one just solved ([`node::retarget_measured`]), and
/// pins the solver node and the properties to the eased size, so siblings, children and ticks lay
/// out at it. Returns whether anything was pinned and the tree needs solving again, and whether
/// this subtree's layout is moving. A tick has no `prior_size` and skips this: its running tween
/// already pins the axis in `properties`.
///
/// An axis with no run of its own follows a descendant's running layout tween instead of starting
/// one: that motion is already eased, and a pass between two of its frames measures it a little
/// past the size on screen, which would pin the axis there until the descendant settles.
///
/// ponytail: an unanimated content change during a descendant's run snaps instead of easing;
/// upgrade: solve once more with descendants at their targets and ease to that.
fn measure_content_sizes(
    tree: &mut taffy::TaffyTree<Measure>,
    node: &mut PreparedNode,
    now: Instant,
) -> Result<(bool, bool), LayoutError> {
    if !node.style.visible {
        return Ok((false, false));
    }
    let (mut pinned, mut inner) = (false, false);
    for child in &mut node.children {
        let PreparedChild::Built(child) = child else { continue };
        let (child_pinned, child_moving) = measure_content_sizes(tree, child, now)?;
        (pinned, inner) = (pinned | child_pinned, inner | child_moving);
    }
    let moving = |this: &PreparedNode| {
        inner
            || this
                .tweens
                .iter()
                .any(|tween| !tween.resting && !tween.done(now) && !node::is_paint_only(tween.property))
    };
    let Some(shown) = node.prior_size.filter(|_| node.properties.contains_key("animate")) else {
        return Ok((pinned, moving(node)));
    };
    let solved = tree.layout(node.taffy).map_err(taffy_failed)?.size;
    // The compositor sizes an allocated root axis, so it never eases.
    let axes = [
        ("width", node.style.width_mode, shown.0, solved.width, node.allocated_axes.0),
        ("height", node.style.height_mode, shown.1, solved.height, node.allocated_axes.1),
    ];
    for (property, mode, shown, measured, allocated) in axes {
        if mode != SizeMode::Content || allocated || (inner && !node.tweens.iter().any(|t| t.property == property)) {
            continue;
        }
        let Some(size) =
            node::retarget_measured(node.kind, &node.properties, &mut node.tweens, property, shown, measured, now)?
        else {
            continue;
        };
        Rc::make_mut(&mut node.properties).insert(property, Value::Number(f64::from(size)));
        let mut style = tree.style(node.taffy).map_err(taffy_failed)?.clone();
        let own = Rc::make_mut(&mut node.style);
        let (dimension, size_mode) = if property == "width" {
            (&mut style.size.width, &mut own.width_mode)
        } else {
            (&mut style.size.height, &mut own.height_mode)
        };
        *dimension = taffy::Dimension::length(size);
        *size_mode = SizeMode::Pixels(size);
        tree.set_style(node.taffy, style).map_err(taffy_failed)?;
        pinned = true;
    }
    Ok((pinned, moving(node)))
}

/// A configured `Content` axis belongs to the root when its protocol allocated that axis:
/// always for `window`/`lock`, and for a `panel` anchored at both opposite edges. A panel's
/// unspanned `Content` axis remains measured from its children.
fn forced_root_size(
    allocated: (bool, bool),
    style: &LayoutStyle,
    available: LogicalSize,
) -> (Option<f32>, Option<f32>) {
    (
        (allocated.0 && style.width_mode == SizeMode::Content).then_some(available.width),
        (allocated.1 && style.height_mode == SizeMode::Content).then_some(available.height),
    )
}

/// The first of the two walks: identity, resolution, parsing and tree construction, in the order
/// the config wrote the nodes.
///
/// Everything that can run Lua or fail happens here, depth-first in declaration order, guaranteeing
/// every getter that runs fires exactly once, in source order. The hand-written pass had to work to keep
/// that, recursing into `Fill` children after their siblings and splitting resolution out of the
/// recursion; here there are no rounds, so declaration and recursion order are the same one.
///
/// `resolved` arrives already resolved and parsed, done by the parent:
/// `taffy_style` needs a child's `margin` and size modes to build the node, so the parse happens
/// in the parent's loop. `Scene::apply_one_instance` does it for a surface root, which has none.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    scene: &mut Scene,
    tree: &mut taffy::TaffyTree<Measure>,
    mut retained: Option<ResolvedNode>,
    kind: &'static str,
    resolved: Resolved,
    parent_flow: (ParentFlow, f32),
    (thawing, reentry, same_flow): (bool, bool, bool),
    lua: &Lua,
    now: Instant,
    depth: u32,
) -> Result<PreparedNode, LayoutError> {
    let (parent_layout, _) = parent_flow;
    // Removed while hidden means removed off screen: no exit plays anywhere under a thaw.
    let thawing = thawing || retained.as_ref().is_some_and(|r| !r.visible);

    let old_mask_target = retained.as_ref().and_then(|node| node.mask_target);
    let old_scroll = retained.as_ref().map_or(0.0, |node| node.scrolled);
    let field_top = retained.as_mut().and_then(|node| node.field_top.take());
    let kept = retained.as_ref().is_some_and(|r| Rc::ptr_eq(&r.layout_style, &resolved.style));
    // A hidden container froze its children without updating their solver styles, so on thaw
    // treat its prior flow as unknown and refresh direct children against `own_flow`.
    let old_flow = retained
        .as_ref()
        .filter(|r| r.visible)
        .map(|r| ParentFlow::of(kind, &r.properties, &r.layout_style))
        .transpose()?;
    let Resolved { properties, style, paint, tweens, movement: move_spec, memo: resolve_memo } = resolved;
    let prior_position = retained.as_ref().filter(|_| !thawing).and_then(|r| prior_position(r, tree, parent_flow));
    let prior_size = retained.as_ref().filter(|_| !thawing).map(|r| (r.rect.width, r.rect.height));
    let movement = if thawing { None } else { retained.as_mut().and_then(|r| r.movement.take()) };
    let allocated_axes = allocated_axes(kind, &properties)?;
    let (id, old_taffy, displayed_source, dissolve, old_children, list_memo, child_table) = match retained {
        Some(r) => (r.id, r.taffy, r.displayed_source, r.dissolve, r.children, r.list_memo, r.child_table),
        None => {
            let id = scene.alloc_id();
            if kind == "textfield" {
                scene.queue_seed(id, &properties)?;
            }
            (id, None, None, None, Vec::new(), None, None)
        }
    };
    // Already leaving children are not paired again: a re-added id is a new node beside the one
    // still fading. Checked first because nothing is usually leaving.
    let (leaving, old_children): (Vec<ResolvedNode>, Vec<ResolvedNode>) =
        if old_children.iter().any(|child| child.leaving) {
            old_children.into_iter().partition(|child| child.leaving)
        } else {
            (Vec::new(), old_children)
        };

    // Before the children, so their ids attach afterwards, and so the `taffy::Style` behind it is
    // gone from the stack by the time this frame recurses (see `new_solver_node`).
    let taffy_id = match old_taffy {
        // Kept under a parent that kept its flow. A leaver's hold (`hold_leavers`) is undone only
        // by the rebuild, so a node with one rebuilds.
        Some(taffy_id) if kept && same_flow && leaving.is_empty() => taffy_id,
        Some(taffy_id) => {
            let measure = measure_for(id, kind, paint.as_ref(), &properties, &style)?;
            update_solver_node(tree, taffy_id, kind, &properties, &style, parent_layout, measure)?;
            taffy_id
        }
        None => {
            let measure = measure_for(id, kind, paint.as_ref(), &properties, &style)?;
            new_solver_node(tree, kind, &properties, &style, parent_layout, measure)?
        }
    };

    // A hidden node's subtree is frozen, not rebuilt (ADR-0124): the children it had keep their
    // ids, properties and last geometry, and none of their signals is read, no `list` item
    // function called, no text measured, until the node is visible again. `taffy_style` already
    // gave the node `Display::None`, so nothing below it could have reached the layout anyway,
    // and `paint`, `hit` and `region` stop at a hidden node. A closed picker of fifty tiles is not
    // rebuilt on every capability push.
    let mut node = PreparedNode {
        id,
        kind,
        allocated_axes,
        style,
        properties,
        paint,
        displayed_source,
        dissolve: advanced_dissolve(dissolve, now),
        taffy: taffy_id,
        children: Vec::new(),
        frozen: old_children,
        tweens,
        move_spec,
        movement,
        prior_position,
        prior_size,
        leaving: Vec::new(),
        list_memo,
        child_table,
        resolve_memo: Some(resolve_memo),
        site: None,
        scrolled: old_scroll,
        field_top,
    };
    if !node.style.visible {
        node.frozen.extend(leaving);
        return Ok(node);
    }
    let (mut fresh_children, mut matched_candidates, mut unclaimed) = children_this_pass(scene, &mut node, lua)?;
    let own_flow = ParentFlow::of(kind, &node.properties, &node.style)?;
    let same_child_flow = old_flow == Some(own_flow);

    node.children.reserve(fresh_children.len());
    let mut failed = Vec::new();
    // Indexed, not `into_iter().zip().enumerate()`: a debug build gives each adapter its own copy
    // of the 744-byte candidate in this frame, one per tree level.
    for index in 0..fresh_children.len() {
        let Some(VirtualNode { kind: child_kind, properties: child_raw, site }) = fresh_children[index].take() else {
            keep_item(
                tree,
                &mut node,
                &mut matched_candidates[index],
                (own_flow, old_scroll),
                lua,
                now,
                (thawing, same_child_flow),
            )?;
            continue;
        };
        // Every failure below names this child, so the message that reaches a human is the path
        // down to the node rather than a property name and a surface (`LayoutError::in_node`).
        // A `child =` has no position to name; `children` entries do.
        let here =
            |err: LayoutError| err.in_node(child_kind, (!node.properties.contains_key("child")).then_some(index), site);

        // Before this child's own getters run, not after: resolving its property map calls back
        // into Lua, and a child the walk is about to refuse must not execute anything on the way
        // to being refused. `depth + 1` is the level this child would occupy. `prepare` does not
        // check again, so every caller checks before it resolves (see `ensure_node_admissible`).
        ensure_node_admissible(child_kind, depth + 1)?;

        if let Some(old) = &matched_candidates[index]
            && let Some(pair) = replaced_in_place(old, child_kind, &child_raw, site)
            && scene.swap_warnings.insert(pair)
        {
            shared::warn!("{}", swap_message(pair));
        }
        let mut reusable = reusable_for(&mut matched_candidates[index], child_kind, &mut unclaimed);
        // #155: skip a retained subtree no written cell reaches.
        if same_child_flow
            && !thawing
            && !reentry
            && keep_allowed()
            && let Some(mut kept) = reusable.take_if(|r| {
                r.site == site
                    && r.taffy.is_some()
                    && r.resolve_memo.as_deref().is_some_and(|m| m.same_raw(&child_raw, lua))
                    && r.subtree.as_ref().is_some_and(|(s, c, _)| !signal::written_since(*s, c))
            })
        {
            let (stamp, cells, _) = kept.subtree.as_mut().expect("checked above");
            signal::note_reads(lua, cells);
            *stamp = signal::write_clock(lua);
            if let Some(memo) = node.list_memo.as_mut() {
                memo.item_read(index, cells, false);
            }
            #[cfg(test)]
            tests::KEPT_SUBTREES.set(tests::KEPT_SUBTREES.get() + 1);
            node.children.push(PreparedChild::Kept(kept));
            continue;
        }
        // A row built before comes back into a windowed list without its entrance (ADR-0374).
        let id = || fields::common::id.read(&child_raw).ok().flatten();
        let seen = |memo: &node::ListMemo| id().and_then(|id| memo.at(&id)).is_some_and(|at| !memo.added[at]);
        let reentry = reentry || reusable.is_none() && node.list_memo.as_deref().is_some_and(seen);

        // This child's one resolve and one parse for this pass, both here rather than inside the
        // recursive call, because the style the call is handed is built from them and a second
        // read of an impure `margin` could answer differently.
        // A list item's reads are its own (ADR-0273).
        let item = node.list_memo.is_some().then(|| ComputedFrame::enter(lua));
        let dropped_before = DroppedValues::count(lua);
        let child = (|| {
            let raw = Rc::clone(&child_raw);
            let resolved = resolve(child_kind, child_raw, reusable.as_mut(), now, lua, reentry, |properties| {
                node::mask_slots::expand(&raw, properties, lua)
            })?;
            let flags = (thawing, reentry, same_child_flow);
            prepare(scene, tree, reusable, child_kind, resolved, (own_flow, old_scroll), flags, lua, now, depth + 1)
        })();
        let dropped = DroppedValues::under_child(lua, dropped_before, here);
        if let (Some(memo), Some(item)) = (node.list_memo.as_mut(), item) {
            memo.item_read(index, &item.finish(), dropped);
        }
        // A broken child does not stop its siblings, so one pass names every broken node. Too deep
        // does: a node holding itself twice would otherwise walk 2^64 paths to the cap.
        match child {
            Ok(mut child) => {
                child.site = site;
                node.children.push(PreparedChild::Built(child));
            }
            Err(err @ LayoutError::TreeTooDeep { .. }) => return Err(err),
            Err(err) => failed.extend(err.into_each().into_iter().map(here)),
        }
    }
    // The rest of this node, its leavers and its taffy children, is skipped: built around a hole,
    // it could only fail again for a child already reported.
    if !failed.is_empty() {
        return Err(LayoutError::many(failed));
    }
    finish_leavers(tree, &mut node, leaving, unclaimed, old_mask_target, thawing, lua, now)?;
    set_solver_children(tree, taffy_id, &node.children)?;
    // A windowed list's room for the items it did not build rides on its first and last shown ones,
    // attached first: `update_solver_node` keeps a parentless node's margin.
    if let Some(memo) = node.list_memo.as_deref_mut() {
        (memo.placed, memo.resized) = (true, false);
        let (lead, trail) = memo.room();
        let visible = |c: &PreparedChild| match c {
            PreparedChild::Built(c) => c.style.visible,
            PreparedChild::Kept(c) => c.visible,
        };
        let first = node.children.iter().position(visible);
        let last = node.children.iter().rposition(visible);
        for (index, child) in node.children.iter_mut().enumerate() {
            let room = (if first == Some(index) { lead } else { 0.0 }, if last == Some(index) { trail } else { 0.0 });
            let (id, kind, taffy, style, paint, props) = match child {
                PreparedChild::Built(c) => (c.id, c.kind, c.taffy, &mut c.style, c.paint.as_ref(), &c.properties),
                PreparedChild::Kept(c) => {
                    (c.id, c.kind, c.taffy.expect("kept"), &mut c.layout_style, c.paint.as_ref(), &c.properties)
                }
            };
            if style.window != room {
                std::rc::Rc::make_mut(style).window = room;
                let measure = measure_for(id, kind, paint, props, style)?;
                update_solver_node(tree, taffy, kind, props, style, own_flow, measure)?;
            }
        }
    }
    Ok(node)
}

/// Moves this node's leavers on and starts exits for the children it dropped. Split from
/// [`prepare`]: it runs after the recursion returns, but its locals would sit in every level's frame.
#[allow(clippy::too_many_arguments)]
fn finish_leavers(
    tree: &mut taffy::TaffyTree<Measure>,
    node: &mut PreparedNode,
    leaving: Vec<ResolvedNode>,
    unclaimed: Vec<ResolvedNode>,
    old_mask_target: Option<NodeId>,
    thawing: bool,
    lua: &Lua,
    now: Instant,
) -> Result<(), LayoutError> {
    // The ones on their way out: those already leaving move on, those the tree just dropped
    // start their exit (ADR-0150). A hidden one, or one with no exit block, is simply gone.
    for child in leaving {
        if let Some(child) = advance_leaving(child, now, lua)? {
            node.leaving.push(child);
        }
    }
    for mut child in unclaimed {
        release_solver_nodes(tree, &mut child);
        // A detached mask must not reappear as independently painted exit content.
        if Some(child.id) != old_mask_target
            && !thawing
            && child.visible
            && node::depart(child.kind, &mut child.tweens, std::rc::Rc::make_mut(&mut child.properties), now, lua)?
        {
            child.freeze_move_for_exit();
            child.leaving = true;
            node.leaving.push(child);
        }
    }
    hold_leavers(tree, node.taffy, &node.style, node.allocated_axes, &node.leaving)
}

/// Which axes the compositor allocates a root, so an omitted extent fills it (ADR-0311). Split from
/// [`prepare`] to keep its frame, one per tree level, small.
pub(super) fn allocated_axes(kind: &str, properties: &PropMap) -> Result<(bool, bool), LayoutError> {
    Ok(match kind {
        "window" | "lock" => (true, true),
        "panel" => {
            let anchor = fields::panel::anchor.read(properties)?;
            (anchor.left && anchor.right, anchor.top && anchor.bottom)
        }
        _ => (false, false),
    })
}

/// A kept `list` item laid out again as it is. Its own frame, like `children_this_pass`, and taken
/// by reference: a debug build copies a node passed by value into [`prepare`]'s frame.
fn keep_item(
    tree: &mut taffy::TaffyTree<Measure>,
    node: &mut PreparedNode,
    kept: &mut Option<ResolvedNode>,
    parent_flow: (ParentFlow, f32),
    lua: &Lua,
    now: Instant,
    (thawing, same_flow): (bool, bool),
) -> Result<(), LayoutError> {
    let mut kept = kept.take().expect("a kept item is paired with itself");
    if same_flow
        && !thawing
        && keep_allowed()
        && kept.taffy.is_some()
        && let Some((stamp, _, _)) = kept.subtree.as_mut()
    {
        *stamp = signal::write_clock(lua);
        #[cfg(test)]
        tests::KEPT_SUBTREES.set(tests::KEPT_SUBTREES.get() + 1);
        node.children.push(PreparedChild::Kept(kept));
        return Ok(());
    }
    let item = prepare_retained(tree, kept, parent_flow, lua, now, true, thawing)?;
    // The list's direction can flip with no change of the item's own. Below it, a parent's axis
    // changes only with that parent's properties, which already refresh it.
    let measure = measure_for(item.id, item.kind, item.paint.as_ref(), &item.properties, &item.style)?;
    update_solver_node(tree, item.taffy, item.kind, &item.properties, &item.style, parent_flow.0, measure)?;
    node.children.push(PreparedChild::Built(item));
    Ok(())
}

/// Each child this pass, paired with its retained node, and the retained nodes left unpaired.
/// `None` for a kept `list` item, laid out again as it is. Leaves on `node` the list memo its
/// items read into. Split from [`prepare`] to keep its frame, one per tree level, small.
#[allow(clippy::type_complexity)]
fn children_this_pass(
    scene: &mut Scene,
    node: &mut PreparedNode,
    lua: &Lua,
) -> Result<(Vec<Option<VirtualNode>>, Vec<Option<ResolvedNode>>, Vec<ResolvedNode>), LayoutError> {
    let view = list_view(node);
    // ADR-0269: nothing the list's own build read has changed, so it keeps its items, in order.
    let (fresh, matched, mut unclaimed) = if let Some(memo) = node.list_memo.as_mut()
        && memo.items.len() == node.frozen.len()
        && memo.still_holds(&node.properties, lua)?
        && let Some(children) = kept_items(memo, &node.frozen, view.as_ref(), &node.properties, lua)?
    {
        let mut retained: Vec<_> = std::mem::take(&mut node.frozen).into_iter().map(Some).collect();
        let (fresh, matched) =
            children.into_iter().map(|(fresh, at)| (fresh, at.and_then(|at| retained[at].take()))).unzip();
        (fresh, matched, retained.into_iter().flatten().collect())
    } else {
        let fresh = if node.kind == "list" {
            let mut at = open_span();
            let res = node::list_children(&node.properties, lua, view.as_ref(), node.list_memo.as_deref());
            close(&mut at, &mut scene.resolve_split.list);
            let (fresh, memo) = res?;
            node.list_memo = Some(Box::new(memo));
            fresh
        } else {
            children_kept(node.kind, &node.properties, &mut node.child_table, lua)?
        };
        let (matched, unclaimed) = pair_children_by_id_then_position(&fresh, std::mem::take(&mut node.frozen))?;
        (fresh.into_iter().map(Some).collect(), matched, unclaimed)
    };
    // Out of the window, not out of the list: hidden, so it goes without an exit (ADR-0150).
    if let Some(memo) = node.list_memo.as_deref() {
        for child in &mut unclaimed {
            let id = node::fields::common::id.read(&child.properties).ok().flatten();
            child.visible &= memo.window.is_none() || id.and_then(|id| memo.at(&id)).is_none();
        }
    }
    Ok((fresh, matched, unclaimed))
}

/// A keyed `list`'s [`node::View`] with `scroll`, once it has been laid out shown.
fn list_view(node: &PreparedNode) -> Option<node::View> {
    let (Some(memo), Some(scroll), true) =
        (node.list_memo.as_deref(), node::signal_at(&node.properties, "scroll"), node.properties.contains_key("key"))
    else {
        return None;
    };
    let asked = scroll.scroll_offset().unwrap_or(0.0);
    // An eased request runs from the offset shown now, so the window stays there.
    let eased = || node::scroll_spec(node.kind, &node.properties).ok().flatten().is_some();
    let (offset, reveal) = match scroll.pending_scroll().filter(|_| !eased()) {
        Some(ScrollRequest::To(to)) => (to, None),
        Some(ScrollRequest::By(by)) => (asked + by, None),
        Some(ScrollRequest::Reveal(index)) => (asked, Some(index)),
        None => (asked, None),
    };
    Some(node::View { length: memo.viewport, offset, reveal })
}

/// A list's children when its own build still holds (ADR-0269), over the window `view` needs
/// (ADR-0374): per child, `None` to keep or the declaration to resolve or build, and its retained
/// index. `None` when a rebuilt item changed kind or `id`, which only a whole build pairs.
///
/// ponytail: that fallback calls those items' `each` a second time this pass. Upgrade: hand the
/// nodes built here to the whole build.
#[allow(clippy::type_complexity)]
fn kept_items(
    memo: &mut node::ListMemo,
    retained: &[ResolvedNode],
    view: Option<&node::View>,
    properties: &PropMap,
    lua: &Lua,
) -> Result<Option<Vec<(Option<VirtualNode>, Option<usize>)>>, LayoutError> {
    let id = |properties: &PropMap| node::fields::common::id.read(properties).ok().flatten();
    let each = fields::list::each.read(properties)?.expect("`each` is required");
    // Past its build, an added item scrolled in is no longer new: it enters without its entrance.
    memo.added.fill(false);
    let from = memo.range();
    let (count, to) = (memo.count(), view.map_or_else(|| memo.window.clone(), |view| memo.replan(view)));
    let mut old: Vec<_> = std::mem::take(&mut memo.items).into_iter().map(Some).collect();
    let range = to.clone().unwrap_or(0..count);
    memo.window = to;
    let (mut slots, mut failed) = (Vec::new(), Vec::new());
    // A memo changed here and then dropped by a whole build or a failed pass is replaced by that
    // build's, or by the rollback's.
    for item in range {
        let was = from.contains(&item).then(|| item - from.start);
        let Some((was, mut item_memo)) = was.and_then(|was| old[was].take().map(|item_memo| (was, item_memo))) else {
            match memo.build_at(item, &each, lua) {
                Ok((node, built)) => slots.push(((Some(node), None), built)),
                Err(err) => failed.push(err),
            }
            continue;
        };
        let kept = &retained[was];
        let declaration = match (item_memo.pass(lua), &kept.resolve_memo) {
            (node::ItemPass::Keep, _) => None,
            (node::ItemPass::Resolve(site), Some(resolved)) => {
                Some(VirtualNode { kind: kept.kind, properties: resolved.raw().clone(), site })
            }
            _ => match item_memo.rebuild(properties, lua) {
                Ok((node, _)) if node.kind != kept.kind || id(&node.properties) != id(&kept.properties) => {
                    return Ok(None);
                }
                Ok((node, rebuilt)) => {
                    item_memo = rebuilt;
                    Some(node)
                }
                Err(err) => {
                    failed.push(err);
                    continue;
                }
            },
        };
        slots.push(((declaration, Some(was)), item_memo));
    }
    if !failed.is_empty() {
        return Err(LayoutError::many(failed));
    }
    let (children, items) = slots.into_iter().unzip();
    memo.items = items;
    Ok(Some(children))
}

/// A missing solver tree leaves only the retained rect, which already carries its parent's scroll.
pub(super) fn prior_position(
    node: &ResolvedNode,
    tree: &taffy::TaffyTree<Measure>,
    parent_flow: (ParentFlow, f32),
) -> Option<(f32, f32)> {
    let (parent_layout, parent_scroll) = parent_flow;
    node.taffy.and_then(|id| tree.layout(id).ok()).map(|layout| (layout.location.x, layout.location.y)).or_else(|| {
        node.visible.then_some(match parent_layout.axis() {
            Some(MainAxis::Horizontal) => (node.rect.x + parent_scroll, node.rect.y),
            Some(MainAxis::Vertical) => (node.rect.x, node.rect.y + parent_scroll),
            None => (node.rect.x, node.rect.y),
        })
    })
}

#[cfg(test)]
pub(super) fn keep_allowed() -> bool {
    !tests::FORCE_BUILT.get()
}

#[cfg(not(test))]
pub(super) const fn keep_allowed() -> bool {
    true
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::layout::node::scene_lua;
    use crate::layout::scene::tests::{applied, apply_at, apply_on_two_outputs, full, surface_from};
    use crate::layout::scene::*;
    use crate::lua::nodes::deserialize_lua_table;
    use crate::text::fonts::covering_file;
    use crate::text::shaping::tests::land;
    use std::sync::mpsc::Sender;

    thread_local! {
        /// Forces every child down `PreparedChild::Built` on this thread (#167).
        pub(in crate::layout::scene) static FORCE_BUILT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Subtrees kept whole as `PreparedChild::Kept` on this thread (#167).
        pub(in crate::layout::scene) static KEPT_SUBTREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(in crate::layout::scene) fn with_forced_built<T>(f: impl FnOnce() -> T) -> T {
        let prev = FORCE_BUILT.replace(true);
        let _reset = std::mem::DropGuard::new(prev, |prev| FORCE_BUILT.set(prev));
        f()
    }

    #[test]
    fn a_hidden_subtree_is_frozen_rather_than_rebuilt_and_thaws_with_its_ids() {
        // The closed picker case (ADR-0124): while `visible` is false no item function runs and
        // the retained children stay, ids included, so showing it again pairs against them.
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"
                built = 0
                return panel { id = "bar", child = column { visible = state("open", true),
                    children = { list { items = state("items", { "a", "b" }), each = function(name)
                        built = built + 1
                        return rect { width = 10, height = 10 }
                    end } } } }"#,
        );
        let built = || lua.globals().get::<i64>("built").unwrap();

        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let shown = scene.surface("bar@TEST").unwrap();
        let ids_before: Vec<NodeId> = shown.children[0].children[0].children.iter().map(|c| c.id).collect();
        assert_eq!(ids_before.len(), 2);
        assert_eq!(built(), 2);

        lua.load(r#"state("open", true):set(false)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let hidden = scene.surface("bar@TEST").unwrap();
        assert!(!hidden.children[0].visible);
        let frozen: Vec<NodeId> = hidden.children[0].children[0].children.iter().map(|c| c.id).collect();
        assert_eq!(frozen, ids_before, "the hidden subtree keeps what it had");
        assert_eq!(built(), 2, "no item function ran for a hidden list");

        lua.load(r#"state("open", true):set(true)"#).exec().unwrap();
        apply_at(&mut scene, &[surface], full(), &shaping, &lua).unwrap();
        let thawed = scene.surface("bar@TEST").unwrap();
        let ids_after: Vec<NodeId> = thawed.children[0].children[0].children.iter().map(|c| c.id).collect();
        assert_eq!(ids_after, ids_before, "showing it again keeps the frozen nodes");
        assert_eq!(built(), 2, "and builds nothing, since nothing the list read has changed (ADR-0269)");
        assert_eq!(thawed.children[0].children[0].children[1].rect.y, 10.0, "and lays them out again");
    }

    #[test]
    fn keyed_list_items_do_not_move_from_frozen_rects_on_thaw() {
        let (lua, surface) = surface_from(
            r#"open = state("open", true)
                spacing = state("spacing", 0)
                built = 0
                return panel { id = "bar", child = column { visible = open, children = {
                    list { spacing = spacing, items = { "a", "b" },
                        key = function(name) return name end,
                        each = function(name)
                            built = built + 1
                            return rect { id = name, width = 10, height = 10, animate = { move = 100 } }
                        end }
                } } }"#,
        );
        let shaping = ShapingHandle::spawn();
        let mut scene = Scene::new();
        let apply =
            |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        fn second(scene: &Scene) -> &ResolvedNode {
            &scene.surface("bar@TEST").unwrap().children[0].children[0].children[1]
        }
        apply(&mut scene);
        assert_eq!(second(&scene).rect.y, 10.0);
        lua.load("open:set(false) spacing:set(20)").exec().unwrap();
        apply(&mut scene);
        lua.load("open:set(true)").exec().unwrap();
        apply(&mut scene);
        assert_eq!(second(&scene).rect.y, 30.0);
        assert!(second(&scene).movement.is_none(), "a frozen position was never painted as a move");

        lua.load("spacing:set(30)").exec().unwrap();
        apply(&mut scene);
        assert!(second(&scene).movement.is_some());
        lua.load("open:set(false)").exec().unwrap();
        apply(&mut scene);
        scene.surfaces.get_mut("bar@TEST").unwrap().children[0].children[0].children[1]
            .movement
            .as_mut()
            .unwrap()
            .started -= std::time::Duration::from_millis(200);
        lua.load("open:set(true)").exec().unwrap();
        apply(&mut scene);
        assert_eq!(second(&scene).rect.y, 40.0);
        assert!(second(&scene).movement.is_none(), "a hidden move cannot resume when the item thaws");
        assert_eq!(lua.globals().get::<usize>("built").unwrap(), 2, "the keyed items were kept");
    }

    /// The `content` of each item of the list at `column[1]`, a leaver included.
    fn list_contents(scene: &Scene) -> Vec<String> {
        let list = &scene.surface("bar@TEST").unwrap().children[0].children[1];
        assert_eq!(list.kind, "list");
        list.children
            .iter()
            .map(|item| match item.properties.get("content") {
                Some(Value::String(s)) => s.to_string_lossy(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// 200 keyed 20 px rows, 2 px apart, in a 100 px scrolling list beside a `clock` rect, counting
    /// `each` calls in `calls`; `list` and `row` add properties, `make(id)` builds another surface.
    /// Each row fades in and out and takes its width from a named state.
    fn windowed_source(list: &str, row: &str) -> String {
        format!(
            r#"s = scroll("s")
            calls = 0
            clock = state("clock", 1)
            shown = state("shown", true)
            all = {{}}
            for i = 1, 200 do all[i] = "r" .. i end
            rows = state("rows", all)
            function make(id)
                return panel {{ id = id, child = column {{ children = {{
                    rect {{ width = clock, height = 1 }},
                    list {{ width = 50, height = 100, spacing = 2, scroll = s, items = rows, visible = shown, {list}
                        key = function(k) return k end,
                        each = function(k)
                            calls = calls + 1
                            local i = tonumber(k:sub(2))
                            return rect {{ height = 20, width = state("w" .. k, 10), opacity = 1, {row}
                                animate = {{ opacity = {{ duration = 100, from = 0 }},
                                    exit = {{ duration = 100, opacity = 0 }} }} }}
                        end }},
                }} }} }}
            end
            return make("bar")"#
        )
    }

    /// [`windowed_source`] laid out once, and a pass that runs `code` first.
    #[allow(clippy::type_complexity)]
    fn windowed(list: &str, row: &str) -> (Scene, mlua::Lua, Box<dyn Fn(&mut Scene, &mlua::Lua, &str)>) {
        let (scene, lua, shaping, surface) = applied(&windowed_source(list, row));
        let pass = move |scene: &mut Scene, lua: &mlua::Lua, code: &str| {
            lua.load(code).exec().unwrap();
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, lua).unwrap();
        };
        (scene, lua, Box::new(pass))
    }

    /// The list on `surface`, and its shown children's keys.
    fn window_on<'a>(scene: &'a Scene, surface: &str) -> (&'a ResolvedNode, Vec<String>) {
        let list = &scene.surface(surface).unwrap().children[0].children[1];
        let shown = list.children.iter().filter(|child| child.in_flow());
        (list, shown.map(|child| node::fields::common::id.read(&child.properties).unwrap().unwrap()).collect())
    }

    fn rows(range: std::ops::RangeInclusive<usize>) -> Vec<String> {
        range.map(|i| format!("r{i}")).collect()
    }

    /// ADR-0374: once laid out, a keyed scrolling list builds its viewport and a viewport past each
    /// edge, and holds room for the rest: a scroll to the end clamps where all 200 rows would, a
    /// `reveal` builds and shows a row outside the window, nothing scrolled out leaves, a reload
    /// still windows, and `items` shrinking past the window clamps to the rows left.
    #[test]
    fn a_keyed_scrolling_list_builds_its_window_and_keeps_its_extent() {
        let (mut scene, lua, pass) = windowed("", "");
        assert_eq!(window_on(&scene, "bar@TEST").1.len(), 200, "the first pass has no viewport to window");
        pass(&mut scene, &lua, "clock:set(2)");
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!(ids, rows(1..=10), "rows starting above 100 + 100 px of overscan");
        assert_eq!(list.children[9].layout_style.window, (0.0, 190.0 * 22.0), "row 10 holds rows 11-200");

        pass(&mut scene, &lua, "s:scroll_to(1e6)");
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!(list.scrolled, 200.0 * 22.0 - 2.0 - 100.0, "the extent of all 200 rows");
        assert_eq!((ids.last().unwrap().as_str(), list.children.last().unwrap().rect.y), ("r200", 80.0));

        pass(&mut scene, &lua, "s:reveal(50)");
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!(list.scrolled, 49.0 * 22.0, "the least move: row 50's top at the viewport's");
        assert_eq!(list.children[ids.iter().position(|id| id == "r50").unwrap()].rect.y, 0.0);
        assert!(list.children.iter().all(|child| !child.leaving));

        // A reload's new `each` voids the carried lengths but keeps their mean.
        let table: mlua::Table = lua.load(windowed_source("", "")).eval().unwrap();
        let reloaded = deserialize_lua_table(&table).unwrap();
        let before = lua.globals().get::<i64>("calls").unwrap();
        apply_at(&mut scene, std::slice::from_ref(&reloaded), full(), &ShapingHandle::spawn(), &lua).unwrap();
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!((ids.len() as i64, list.scrolled), (lua.globals().get::<i64>("calls").unwrap() - before, 1078.0));
        assert!(ids.len() < 20 && list.children.iter().all(|row| row.tweens.is_empty()), "no fade in");

        lua.load(r#"local t = {} for i = 1, 20 do t[i] = "r" .. i end rows:set(t)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&reloaded), full(), &ShapingHandle::spawn(), &lua).unwrap();
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!((list.scrolled, ids.last().unwrap().as_str()), (20.0 * 22.0 - 2.0 - 100.0, "r20"));
        assert!(list.children.iter().any(|child| child.leaving), "removed rows play their exit");
    }

    /// A shift builds only the rows entering the window, without their entrance, and keeps the
    /// rest; a row scrolled out comes back with its named state; a wheel moves the window in place
    /// until it needs another; a list shown again keeps its window; and rows added while out of
    /// view enter without their entrance once their own build is past.
    #[test]
    fn a_window_shift_builds_only_new_rows_without_their_entrance() {
        let (mut scene, lua, pass) = windowed("", "");
        let calls = || lua.globals().get::<i64>("calls").unwrap();
        let signal = crate::lua::signal::from_userdata(&lua.globals().get("s").unwrap()).unwrap();
        assert!(window_on(&scene, "bar@TEST").0.children[0].tweens.iter().any(|tween| tween.property == "opacity"));
        pass(&mut scene, &lua, r#"clock:set(2) state("wr1", 10):set(30)"#);
        let (before, r5) = (calls(), window_on(&scene, "bar@TEST").0.children[4].id);

        assert_eq!(scene.scroll_in_place(&signal, 50.0, &lua).map(|moved| moved.len()), Some(1), "inside the window");
        assert_eq!(scene.scroll_in_place(&signal, 100.0, &lua), None, "it needs rows past 11");
        pass(&mut scene, &lua, "s:scroll_to(150)");
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!((ids, calls() - before), (rows(3..=16), 6), "rows 11-16 only");
        assert_eq!(list.children[2].id, r5, "row 5 kept its node");
        assert!(list.children[13].tweens.is_empty(), "row 16 was built before: no fade in");

        let before = calls();
        pass(&mut scene, &lua, "shown:set(false)");
        pass(&mut scene, &lua, "shown:set(true)");
        assert_eq!(calls() - before, 0, "shown again, it keeps its window");

        pass(&mut scene, &lua, "rows:set({})");
        pass(&mut scene, &lua, "rows:set(all)");
        let (list, ids) = window_on(&scene, "bar@TEST");
        assert_eq!((ids[0].as_str(), list.children[0].rect.width), ("r1", 30.0), "a named state outlives the node");
        assert!(!list.children[0].tweens.is_empty(), "added in view, row 1 fades in");
        pass(&mut scene, &lua, "s:scroll_to(150)");
        assert!(window_on(&scene, "bar@TEST").0.children[13].tweens.is_empty(), "added out of view, row 16 does not");
    }

    /// 200 keyed rows, each a `text` of `row` (Lua, of `i`) in a `row`, in a 100 px horizontal
    /// list on `s`, beside a `●` text, under a column masked by its child `m` (`kids`), shaped on a
    /// handle whose `lookup`s each wait for one send on the sender or its drop. At 10 px a box is
    /// 6 px and `●` 8.94. Also a pass on one output that runs `code` first.
    #[allow(clippy::type_complexity)]
    fn face_list(
        row: &str,
        lookup: impl Fn(char) -> Option<std::path::PathBuf> + Send + 'static,
    ) -> Option<(ShapingHandle, Sender<()>, mlua::Lua, VirtualNode, Box<dyn Fn(&mut Scene, &mlua::Lua, &str)>)> {
        let (shaping, open) = crate::text::shaping::tests::gated_shots_fixture(lookup)?;
        let (lua, surface) = surface_from(&format!(
            r#"s = scroll("s")
            anim = state("anim", {{}})
            shown = state("shown", true)
            local all = {{}} for i = 1, 200 do all[i] = "r" .. i end
            L = list {{ width = 100, height = 20, direction = "horizontal", scroll = s, animate = anim,
                visible = shown, items = all, key = function(k) return k end, each = function(k)
                    local i = tonumber(k:sub(2))
                    return row {{ visible = not (hide and hide(i)), children = {{ text {{ font_size = 10, content = {row} }} }} }}
                end }}
            dot = text {{ font_size = 10, content = "●" }}
            kids = state("kids", {{ L, dot, rect {{ id = "m", width = 1, height = 1 }} }})
            return panel {{ id = "bar", child = column {{ mask = {{ node = "m" }}, children = kids }} }}"#
        ));
        let (handle, at) = (shaping.clone(), surface.clone());
        let pass = move |scene: &mut Scene, lua: &mlua::Lua, code: &str| {
            lua.load(code).exec().unwrap();
            apply_at(scene, std::slice::from_ref(&at), full(), &handle, lua).unwrap();
        };
        Some((shaping, open, lua, surface, Box::new(pass)))
    }

    /// Rows 1-20 and 181-200 six `●`, the rest `a`: boxed rows before and past a window at 1000 px.
    const BOXED_ENDS: &str = r#"(i <= 20 or i > 180) and "●●●●●●" or "a""#;

    /// The list on `instance`: its room before and after the window, its offset, and its first row
    /// at or past the viewport's start with that row's x.
    fn face_list_on(scene: &Scene, instance: &str) -> ((f32, f32), f32, Option<(NodeId, f32)>) {
        let list = &scene.surface(instance).unwrap().children[0].children[0];
        let row = list.children.iter().find(|row| row.in_flow() && row.rect.x >= 0.0).map(|row| (row.id, row.rect.x));
        (list.list_memo.as_deref().unwrap().room(), list.scrolled, row)
    }

    /// #125: a face landing voids a list's boxed sizes past its window, on each of two outputs
    /// sharing its `scroll`, and writes neither the offset nor the rows' place.
    #[test]
    fn a_face_landing_voids_the_boxed_sizes_past_a_window_on_two_outputs() {
        let Some((shaping, open, lua, surface, _)) = face_list(BOXED_ENDS, covering_file) else { return };
        let mut scene = Scene::new();
        let pass = |scene: &mut Scene, code: &str| {
            lua.load(code).exec().unwrap();
            apply_on_two_outputs(scene, &surface, &shaping, &lua).unwrap();
            ["bar@LEFT", "bar@RIGHT"].map(|instance| face_list_on(scene, instance))
        };
        pass(&mut scene, "");
        let before = pass(&mut scene, "s:scroll_to(1000)");
        land(&shaping, open);
        pass(&mut scene, "");
        for (before, after) in before.iter().zip(pass(&mut scene, "")) {
            assert_eq!((after.0.0, after.1, after.2), (before.0.0, before.1, before.2), "nothing before it moves");
            assert!(after.0.1 < before.0.1, "rows 181-200 are narrower estimates now");
        }
    }

    /// #125, the common path: a landing for a face no row uses leaves the list as it was, its
    /// sizes, offset and a running scroll run included.
    #[test]
    fn a_face_landing_leaves_a_list_whose_rows_never_boxed_untouched() {
        let Some((shaping, open, lua, _, pass)) = face_list(r#"string.rep("a", i % 5 + 1)"#, covering_file) else {
            return;
        };
        let mut scene = Scene::new();
        pass(&mut scene, &lua, "");
        pass(&mut scene, &lua, "s:scroll_to(1000)");
        pass(&mut scene, &lua, "anim:set({ scroll = 60000 }) s:scroll_by(50)");
        let run = |scene: &Scene| {
            let list = &scene.surface("bar@TEST").unwrap().children[0].children[0];
            (list.tweens.len(), node::scroll_target(&list.tweens))
        };
        let before = (face_list_on(&scene, "bar@TEST").0, run(&scene));
        assert_eq!(before.1.0, 1, "a minute-long run");
        land(&shaping, open);
        pass(&mut scene, &lua, "");
        pass(&mut scene, &lua, "");
        assert_eq!((face_list_on(&scene, "bar@TEST").0, run(&scene)), before);
    }

    /// A `clock` text beside a `list` of `items`, counting `each` calls in `built`. `item` is the
    /// body of `each(name)`.
    fn clock_beside_a_list(item: &str) -> (mlua::Lua, VirtualNode) {
        surface_from(&format!(
            r#"built = 0
            clock = state("clock", "0")
            items = state("items", {{ "a", "b", "c" }})
            return panel {{ id = "bar", child = column {{ children = {{
                text {{ content = clock }},
                list {{ items = items, key = function(name) return name end, each = function(name)
                    built = built + 1
                    {item}
                end }},
            }} }} }}"#
        ))
    }

    #[test]
    fn a_signal_read_by_each_or_bound_in_an_item_or_under_items_rebuilds_the_list() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"built = 0
            clock = state("clock", "0")
            suffix = state("suffix", "!")
            shown = state("shown", "x")
            filter = state("filter", "")
            limit = state("limit", 10)
            local all = { "ab", "ac", "b" }
            local source = computed({ filter }, function(f)
                local out = {}
                for _, n in ipairs(all) do if n:find(f, 1, true) then out[#out + 1] = n end end
                return out
            end)
            return panel { id = "bar", child = column { children = {
                text { content = clock },
                list { items = source, limit = limit, each = function(name)
                    built = built + 1
                    return row { children = { text { content = name .. suffix:get() }, text { content = shown } } }
                end },
            } } }"#,
        );
        let apply =
            |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let rows = |scene: &Scene| -> Vec<String> {
            scene.surface("bar@TEST").unwrap().children[0].children[1]
                .children
                .iter()
                .map(|row| {
                    row.children
                        .iter()
                        .map(|t| t.properties.get("content").unwrap().as_string().unwrap().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("")
                })
                .collect()
        };
        let built = || lua.globals().get::<i64>("built").unwrap();

        apply(&mut scene);
        assert_eq!(rows(&scene), ["ab!x", "ac!x", "b!x"]);
        lua.load(r#"clock:set("1")"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(built(), 3, "the computed source's own state is unchanged");

        lua.load(r#"suffix:set("?")"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(rows(&scene), ["ab?x", "ac?x", "b?x"], "a `:get()` inside `each`");

        lua.load(r#"shown:set("y")"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(rows(&scene), ["ab?y", "ac?y", "b?y"], "a signal bound inside a built item");

        lua.load(r#"filter:set("a")"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(rows(&scene), ["ab?y", "ac?y"], "a state under a computed `source`");

        lua.load(r#"limit:set(1)"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(rows(&scene), ["ab?y"], "the list's own `limit`");
    }

    /// The instance must stay a reader of the source across a pass that skipped reading it, or the
    /// next write to it would re-resolve nothing.
    #[test]
    fn a_pass_that_skips_a_list_still_leaves_its_surface_reading_the_source() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let lua = scene_lua();
        let dirty = crate::lua::signal::DirtyFlag::new();
        crate::lua::signal::register(&lua, dirty.clone()).unwrap();
        let table: mlua::Table = lua
            .load(
                r#"clock = state("clock", "0")
                items = state("items", { "a" })
                return panel { id = "bar", child = column { children = {
                    text { content = clock },
                    list { items = items:map(function(all) return all end), each = function(name)
                        return text { content = name }
                    end },
                } } }"#,
            )
            .eval()
            .unwrap();
        let surface = deserialize_lua_table(&table).unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        lua.load(r#"clock:set("1")"#).exec().unwrap();
        assert_eq!(dirty.take_scope(&lua), crate::lua::signal::DirtyScope::Instances(vec!["bar@TEST".into()]));
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();

        lua.load(r#"items:set({ "b" })"#).exec().unwrap();
        assert_eq!(dirty.take_scope(&lua), crate::lua::signal::DirtyScope::Instances(vec!["bar@TEST".into()]));
    }

    #[test]
    fn a_new_evaluation_builds_its_list_again_over_an_unchanged_source() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = clock_beside_a_list("return text { content = name }");
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();

        let table: mlua::Table = lua
            .load(
                r#"return panel { id = "bar", child = column { children = {
                    text { content = clock },
                    list { items = items, each = function(name) return text { content = name .. "2" } end },
                } } }"#,
            )
            .eval()
            .unwrap();
        let reloaded = deserialize_lua_table(&table).unwrap();
        apply_at(&mut scene, &[reloaded], full(), &shaping, &lua).unwrap();
        assert_eq!(list_contents(&scene), ["a2", "b2", "c2"]);
    }

    /// Leavers and running tweens live on the retained items a skipped build keeps, and move on as
    /// they would in a build.
    #[test]
    fn a_skipped_build_keeps_a_leaver_leaving_and_a_tween_running() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = clock_beside_a_list(
            r#"return text { id = name, content = name, font_size = size,
                animate = { font_size = { duration = 60000 }, exit = { duration = 60000, opacity = 0 } } }"#,
        );
        lua.load(r#"size = state("size", 10)"#).exec().unwrap();
        let apply =
            |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        apply(&mut scene);

        lua.load(r#"items:set({ "a", "b" }) size:set(20)"#).exec().unwrap();
        apply(&mut scene);
        let list = |scene: &Scene| scene.surface("bar@TEST").unwrap().children[0].children[1].clone();
        let before = list(&scene);
        assert_eq!(before.children.iter().map(|c| c.leaving).collect::<Vec<_>>(), [false, false, true]);
        let started = before.children[0].tweens[0].started;

        lua.load(r#"clock:set("1")"#).exec().unwrap();
        apply(&mut scene);
        assert_eq!(lua.globals().get::<i64>("built").unwrap(), 5, "3, then 2 for the new source, then none");
        let after = list(&scene);
        assert_eq!(after.children.iter().map(|c| c.leaving).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(after.children[0].tweens[0].started, started, "the tween runs on rather than restarting");
        assert_eq!(
            after.children.iter().map(|c| c.id).collect::<Vec<_>>(),
            before.children.iter().map(|c| c.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_child_removed_while_hidden_plays_no_exit_on_thaw() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"panel { id = "bar", child = column { visible = state("open", true),
                children = { list { items = state("items", { "a", "b" }), each = function(name)
                    return rect { id = name, width = 10, height = 10,
                        animate = { exit = { duration = 100, opacity = 0 } } }
                end } } } }"#,
        );
        lua.load(r#"state("open", true):set(false) state("items", {}):set({ "b" })"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        lua.load(r#"state("open", true):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let list = &scene.surface("bar@TEST").unwrap().children[0].children[0];
        assert_eq!(
            list.children.len(),
            1,
            "a is gone, not leaving: {:?}",
            list.children.iter().map(|c| c.leaving).collect::<Vec<_>>()
        );
    }

    /// One failed pass names every broken node, and the rollback still keeps the prior scene.
    #[test]
    fn a_failed_pass_reports_every_broken_node_and_keeps_the_prior_scene() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, good) = surface_from(r#"panel { id = "bar", child = rect { width = 10, height = 10 } }"#);
        apply_at(&mut scene, &[good], full(), &shaping, &lua).unwrap();
        let (lua, bad) = surface_from(
            r#"panel { id = "bar", child = column { children = {
                   text { content = 1 },
                   row { children = { text { content = "fine" }, text { content = 2 } } },
                   rect { width = "wide" },
               } } }"#,
        );

        let err = apply_at(&mut scene, &[bad], full(), &shaping, &lua).unwrap_err().to_string();

        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 4, "a count, then one line per broken node: {err}");
        assert_eq!(lines[0], "3 nodes failed:");
        assert!(
            lines[1].starts_with("  shell.lua:2: text[1]: invalid value for `content`: expected a string")
                && lines[1].contains("(at panel (shell.lua:1) > column (shell.lua:1) on `bar@TEST`)"),
            "{err}"
        );
        assert!(
            lines[2].starts_with("  shell.lua:3: text[2]:")
                && lines[2].contains("column (shell.lua:1) > row[2] (shell.lua:3) on"),
            "{err}"
        );
        assert!(
            lines[3].starts_with("  shell.lua:4: rect[3]:") && lines[3].contains("column (shell.lua:1) on `bar@TEST`)"),
            "{err}"
        );
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].kind, "rect", "the prior scene stays");
    }

    fn field_panel(field: &str) -> (mlua::Lua, VirtualNode) {
        surface_from(&format!(r#"panel {{ id = "bar", child = row {{ children = {{ {field} }} }} }}"#))
    }

    /// `lives` keeps each pass's Lua alive: the retained tree still holds its strings.
    fn seeds_after(scene: &mut Scene, lives: &mut Vec<mlua::Lua>, field: &str) -> Vec<String> {
        let (lua, surface) = field_panel(field);
        apply_at(scene, &[surface], full(), &ShapingHandle::spawn(), &lua).unwrap();
        lives.push(lua);
        scene.take_seeds().into_iter().map(|(_, text)| text).collect()
    }

    #[test]
    fn a_textfield_is_seeded_once_when_its_node_enters_the_tree() {
        let mut scene = Scene::new();
        let mut lives = Vec::new();
        let field = |id: &str, text: &str| {
            format!(r#"textfield {{ id = "{id}", initial_text = "{text}", on_change = function() end }}"#)
        };
        assert_eq!(seeds_after(&mut scene, &mut lives, &field("a", "one")), ["one"]);
        assert!(seeds_after(&mut scene, &mut lives, &field("a", "two")).is_empty(), "a later value is ignored");
        assert_eq!(seeds_after(&mut scene, &mut lives, &field("b", "two")), ["two"], "a changed id is a new node");
        assert!(seeds_after(&mut scene, &mut lives, "rect { id = \"b\", width = 1, height = 1 }").is_empty());
        assert_eq!(
            seeds_after(&mut scene, &mut lives, &field("b", "three")),
            ["three"],
            "leaving and returning re-seeds"
        );
    }

    #[test]
    fn writing_a_seed_signal_alone_does_not_re_resolve_the_field_but_a_new_field_seeds_it() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"seed = state("seed", "a")
            return panel { id = "bar", child = row { children = {
                textfield { id = "old", initial_text = seed, on_change = function() end } } } }"#,
        );
        let held = |scene: &Scene| {
            let field = &scene.surface("bar@TEST").unwrap().children[0].children[0];
            node::fields::textfield::initial_text.read(&field.properties).unwrap()
        };
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(held(&scene), "a");
        lua.load(r#"seed:set("b")"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(held(&scene), "a", "the write left the resolve memo standing");
        let field = &scene.surface("bar@TEST").unwrap().children[0].children[0];
        assert_eq!(field.current_initial_text(&lua), "b", "a re-armed autofocus reads the signal now");
        for unset_or_unsettable in ["nil", r#""a\nb""#, "42"] {
            lua.load(format!("seed:set({unset_or_unsettable})")).exec().unwrap();
            assert_eq!(field.current_initial_text(&lua), "", "{unset_or_unsettable} arms an empty draft");
        }
        lua.load(r#"seed:set("a\255")"#).exec().unwrap();
        assert_eq!(field.current_initial_text(&lua), "a\u{FFFD}", "bytes that are not UTF-8 are replaced, not dropped");
        lua.load(r#"seed:set("b")"#).exec().unwrap();
        scene.take_seeds();
        let table: mlua::Table = lua
            .load(
                r#"return panel { id = "bar", child = row { children = {
                    textfield { id = "new", initial_text = seed, on_change = function() end } } } }"#,
            )
            .eval()
            .unwrap();
        apply_at(&mut scene, &[deserialize_lua_table(&table).unwrap()], full(), &shaping, &lua).unwrap();
        assert_eq!(scene.take_seeds().into_iter().map(|(_, text)| text).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn a_secure_submit_seed_or_an_unsettable_one_fails_the_pass_and_a_failed_pass_queues_none() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let secure = r#"textfield { initial_text = "hunter2", secure_submit = { capability = "lock", action = "authenticate" } }"#;
        let (lua, surface) = field_panel(secure);
        let err = apply_at(&mut scene, &[surface], full(), &shaping, &lua).unwrap_err().to_string();
        assert!(err.contains("initial_text"), "{err}");
        let (lua, surface) = field_panel(r#"textfield { initial_text = "a\nb", on_change = function() end }"#);
        let err = apply_at(&mut scene, &[surface], full(), &shaping, &lua).unwrap_err().to_string();
        assert!(err.contains("initial_text"), "{err}");
        assert!(scene.take_seeds().is_empty(), "a rolled-back pass leaves no seed for a reused id");
    }

    #[test]
    fn removed_subtree_values_survive_rollback_and_are_reclaimed_on_success() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, original) = surface_from(
            r#"panel { id = "bar", child = row { children = {
                rect { id = "gone", children = { rect {} } },
            } } }"#,
        );
        apply_at(&mut scene, &[original], full(), &shaping, &lua).unwrap();

        // Only the retained properties own these tables. No VirtualNode, resolved snapshot,
        // or Lua closure keeps them alive; the observer has weak values.
        let weak: mlua::Table = lua.load(r#"return setmetatable({}, { __mode = "v" })"#).eval().unwrap();
        let outer = &mut scene.surfaces.get_mut("bar@TEST").unwrap().children[0].children[0];
        for (index, node) in
            std::iter::once(&mut outer.properties).chain(std::iter::once(&mut outer.children[0].properties)).enumerate()
        {
            let value = lua.create_table().unwrap();
            weak.set(index + 1, value.clone()).unwrap();
            std::rc::Rc::make_mut(node).insert("lifetime_probe", Value::Table(value));
        }
        let next_id_before = scene.next_id;
        let instances = [SurfaceInstance {
            instance_id: "bar@TEST".to_string(),
            declared_id: "bar".to_string(),
            output: "TEST".to_string(),
            available: full(),
            measured_axes: (false, false),
        }];
        let parse = |source: &str| {
            let table: mlua::Table = lua.load(source).eval().unwrap();
            deserialize_lua_table(&table).unwrap()
        };

        // Matching drops the old subtree before the second fresh child fails its parse.
        let invalid = parse(
            r#"return panel { id = "bar", child = row { children = {
            rect { id = "new" }, rect { width = "invalid" },
        } } }"#,
        );
        assert!(matches!(
            scene.apply(&[invalid], &instances, &shaping, &lua),
            Err(LayoutError::InvalidProperty { property, .. }) if property == "width"
        ));
        lua.gc_collect().unwrap();
        assert!(weak.get::<Option<mlua::Table>>(1).unwrap().is_some());
        assert!(weak.get::<Option<mlua::Table>>(2).unwrap().is_some());
        assert_eq!(scene.next_id, next_id_before);

        let replacement = parse(
            r#"return panel { id = "bar", child = row { children = {
            rect { id = "new" },
        } } }"#,
        );
        let error = scene
            .apply_admitting(
                std::slice::from_ref(&replacement),
                &instances,
                &shaping,
                &lua,
                |_, _| {
                    lua.gc_collect().unwrap();
                    assert!(weak.get::<Option<mlua::Table>>(1).unwrap().is_some());
                    assert!(weak.get::<Option<mlua::Table>>(2).unwrap().is_some());
                    Err(node::invalid("child", "veto"))
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(error, LayoutError::InvalidProperty { property, .. } if property == "child"));
        lua.gc_collect().unwrap();
        assert!(weak.get::<Option<mlua::Table>>(1).unwrap().is_some());
        assert!(weak.get::<Option<mlua::Table>>(2).unwrap().is_some());
        assert_eq!(scene.next_id, next_id_before);
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].children[0].children.len(), 1);

        scene.apply(&[replacement], &instances, &shaping, &lua).unwrap();
        lua.gc_collect().unwrap();
        assert!(weak.get::<Option<mlua::Table>>(1).unwrap().is_none());
        assert!(weak.get::<Option<mlua::Table>>(2).unwrap().is_none());
        assert_eq!(scene.census().1, 3);
    }

    #[test]
    fn a_list_with_key_keeps_existing_items_node_ids_when_a_new_element_is_inserted_at_the_front() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let each = r#"function(item) return rect { width = item.n, height = 1 } end"#;
        let key = r#"function(item) return item.id end"#;
        let (_lua1, surface_v1) = surface_from(&format!(
            r#"panel {{ id = "bar", child = list {{
                items = {{ {{ id = "a", n = 1 }}, {{ id = "b", n = 2 }}, {{ id = "c", n = 3 }} }},
                key = {key},
                each = {each},
            }} }}"#
        ));
        apply_at(&mut scene, &[surface_v1], full(), &shaping, &_lua1).unwrap();
        let (a_id, b_id, c_id) = {
            let list = &scene.surfaces.get("bar@TEST").unwrap().children[0].children;
            (list[0].id, list[1].id, list[2].id)
        };

        let (_lua2, surface_v2) = surface_from(&format!(
            r#"panel {{ id = "bar", child = list {{
                items = {{ {{ id = "z", n = 9 }}, {{ id = "a", n = 1 }}, {{ id = "b", n = 2 }}, {{ id = "c", n = 3 }} }},
                key = {key},
                each = {each},
            }} }}"#
        ));
        apply_at(&mut scene, &[surface_v2], full(), &shaping, &_lua2).unwrap();
        let list = &scene.surfaces.get("bar@TEST").unwrap().children[0].children;

        assert_eq!(list.len(), 4);
        assert_eq!(list[1].id, a_id, "a kept its retained node despite z inserted above it");
        assert_eq!(list[2].id, b_id, "b kept its retained node despite z inserted above it");
        assert_eq!(list[3].id, c_id, "c kept its retained node despite z inserted above it");
        assert!(
            list[0].id != a_id && list[0].id != b_id && list[0].id != c_id,
            "z is a genuinely new key, so it must get a freshly allocated node, not one borrowed from a's old slot"
        );
    }

    #[test]
    fn a_malformed_list_is_a_layout_error_naming_the_property() {
        let shaping = ShapingHandle::spawn();
        let item = "each = function(item) return rect {} end";
        for (fields, property, needle) in [
            (format!("items = 5, {item}"), "items", ""),
            ("items = { 1 }".to_string(), "each", ""),
            (r#"items = { 1 }, each = "nope""#.to_string(), "each", ""),
            (r#"items = { 1 }, each = function(item) error("boom") end"#.to_string(), "each", "boom"),
            ("items = { 1 }, each = function(item) return 5 end".to_string(), "each", ""),
            (format!(r#"items = {{ 1 }}, key = "nope", {item}"#), "key", ""),
            (format!("items = {{ 1 }}, key = function(item) return 5 end, {item}"), "key", ""),
        ] {
            let mut scene = Scene::new();
            let (lua, surface) = surface_from(&format!(r#"panel {{ id = "bar", child = list {{ {fields} }} }}"#));
            let err = apply_at(&mut scene, &[surface], full(), &shaping, &lua).unwrap_err();
            assert!(
                matches!(&err, LayoutError::InvalidProperty { property: got, detail, .. } if got == property && detail.contains(needle)),
                "{fields}: {err:?}"
            );
        }
    }

    #[test]
    fn a_panel_forces_only_omitted_axes_anchored_at_both_edges() {
        let shaping = ShapingHandle::spawn();
        for (anchor, sizing, size) in [
            ("top = true, left = true, right = true", ", height = 32", (1000.0, 32.0)),
            ("top = true, bottom = true", "", (40.0, 500.0)),
            ("top = true, left = true", ", height = 32", (40.0, 32.0)),
            ("top = true, left = true, right = true", ", width = 200, height = 32", (200.0, 32.0)),
            ("top = true, left = true, right = true", ", width = \"50%\", height = 32", (500.0, 32.0)),
            ("top = true, left = true, right = true", ", width = \"fill\", height = 32", (1000.0, 32.0)),
            ("top = true, left = true, right = true", ", max_width = 300, height = 32", (300.0, 32.0)),
            ("top = true, bottom = true", ", max_height = 250", (40.0, 250.0)),
        ] {
            let source = format!(
                r#"panel {{ id = "bar", anchor = {{ {anchor} }}{sizing}, child = rect {{ width = 40, height = 10 }} }}"#
            );
            let (lua, surface) = surface_from(&source);
            let mut scene = Scene::new();
            apply_at(&mut scene, &[surface], full(), &shaping, &lua).unwrap();
            let root = scene.surface("bar@TEST").unwrap();
            assert_eq!((root.rect.width, root.rect.height), size, "{source}");
        }
    }

    #[test]
    fn an_unsized_allocated_root_and_its_fill_child_take_the_configured_size() {
        let shaping = ShapingHandle::spawn();
        for (kind, anchor) in [
            ("window", ""),
            ("lock", ""),
            ("panel", "anchor = { top = true, bottom = true, left = true, right = true },"),
        ] {
            let (lua, surface) = surface_from(&format!(
                r#"{{ kind = "{kind}", id = "root", {anchor}
                    child = column {{ width = "fill", height = "fill", children = {{ rect {{ width = 3000, height = 5000 }} }} }} }}"#
            ));
            let mut scene = Scene::new();
            for available in
                [LogicalSize { width: 1920.0, height: 1168.0 }, LogicalSize { width: 800.0, height: 400.0 }]
            {
                apply_at(&mut scene, std::slice::from_ref(&surface), available, &shaping, &lua).unwrap();
                let root = scene.surface("root@TEST").unwrap();
                let size = (available.width, available.height);
                assert_eq!((root.rect.width, root.rect.height), size, "{kind}");
                assert_eq!((root.children[0].rect.width, root.children[0].rect.height), size, "{kind}");
            }
        }
    }

    /// ADR-0294: the solver tree outlives the pass. A colour write reuses every solver node and lays
    /// nothing out; a size, text, visibility or children write lays out what it moved, and a
    /// dropped node leaves the solver tree with it.
    #[test]
    fn a_paint_only_pass_lays_nothing_out_and_a_layout_write_still_moves_geometry() {
        use super::super::solver::tests::{SOLVER_UPDATES, SOLVES};
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r##"accent = state("accent", "#101010")
            w = state("w", 10)
            label = state("label", "a")
            shown = state("shown", true)
            local function tile(i) return row { height = 20, background = accent, children = {
                rect { width = w, height = 10 }, text { content = i == 1 and label or "b" } } } end
            kids = state("kids", { tile(1), row { visible = shown, height = 30 }, tile(3) })
            return panel { id = "bar", child = column { children = kids } }"##,
        );
        let pass = |scene: &mut Scene, write: &str| {
            lua.load(write).exec().unwrap();
            SOLVES.set(0);
            SOLVER_UPDATES.set(0);
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            let root = scene.surface("bar@TEST").unwrap();
            let solver = &scene.solver_trees["bar@TEST"];
            let live = |node: &ResolvedNode| -> usize {
                fn count(node: &ResolvedNode) -> usize {
                    usize::from(node.taffy.is_some()) + node.children.iter().map(count).sum::<usize>()
                }
                count(node)
            };
            assert_eq!(solver.total_node_count(), live(root), "a dropped node leaves the solver tree");
            fn ids(node: &ResolvedNode, out: &mut Vec<Option<taffy::NodeId>>) {
                out.push(node.taffy);
                node.children.iter().for_each(|child| ids(child, out));
            }
            let mut taffy = Vec::new();
            ids(root, &mut taffy);
            let column = &root.children[0];
            let rects: Vec<LogicalRect> = column.children.iter().map(|tile| tile.rect).collect();
            (SOLVES.get(), taffy, rects, column.children[0].children[1].rect.width)
        };
        let (_, before, rects, label_width) = pass(&mut scene, "");

        let (solves, after, moved, _) = pass(&mut scene, r##"accent:set("#202020")"##);
        assert_eq!(solves, 0, "a colour write lays nothing out");
        assert_eq!(SOLVER_UPDATES.get(), 2, "kept children and ancestors skip solver node refreshes");
        assert_eq!(after, before, "and keeps every solver node");
        assert_eq!(moved, rects);
        assert_eq!(
            scene.surface("bar@TEST").unwrap().children[0].children[0].properties["background"]
                .as_string()
                .unwrap()
                .to_string_lossy(),
            "#202020",
            "the colour still lands"
        );

        let (solves, after, _, _) = pass(&mut scene, "w:set(50)");
        assert_eq!((solves, &after), (1, &before), "a size write lays out the same solver nodes again");
        assert_eq!(SOLVER_UPDATES.get(), 2, "only the two changed rects refresh their solver nodes");
        let text_x = scene.surface("bar@TEST").unwrap().children[0].children[0].children[1].rect.x;
        assert_eq!(text_x, 50.0, "and moves the sibling after the grown rect");

        let (solves, _, _, wider) = pass(&mut scene, r#"label:set("a much longer label")"#);
        assert_eq!(solves, 1);
        assert!(wider > label_width, "a text write measures again: {label_width} -> {wider}");

        let (_, _, hidden, _) = pass(&mut scene, "shown:set(false)");
        assert_eq!(hidden[2].y, rects[1].y, "a hidden row gives up its slot");
        let (_, _, thawed, _) = pass(&mut scene, "shown:set(true)");
        assert_eq!(thawed[2].y, rects[2].y, "and takes it back when shown");

        let (solves, _, dropped, _) = pass(&mut scene, "kids:set({ kids:get()[3] })");
        assert_eq!((solves, dropped.len(), dropped[0].y), (1, 1, 0.0), "the kept row moves up to the top");
    }

    #[test]
    fn node_mask_reconciles_reacts_and_refuses_missing_targets_transactionally() {
        use crate::geometry::LogicalPoint;
        use crate::layout::{
            hit::{contains_node, hit_path},
            paint,
        };
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r##"
            alpha = state("alpha", 1)
            selected = state("selected", { node = "shape" })
            kids = state("kids", {
                rect { id = "shape", width = 20, height = 20, opacity = alpha,
                    background = "#ffffff", on_click = function() end,
                    children = { textfield { width = 10, height = 10, autofocus = true,
                        on_change = function() end } } },
                rect { id = "other", width = 10, height = 10, background = "#ffffff" }
            })
            return panel { id = "bar", child = rect { width = 40, height = 40,
                background = "#ff0000", mask = selected, children = kids } }
        "##,
        );
        let pass = |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua);
        pass(&mut scene).unwrap();
        let root = scene.surface("bar@TEST").unwrap();
        let id = root.children[0].mask_child().unwrap().id;
        let old = paint::build(root, 1.0, None);
        assert!(!contains_node(root, id));
        assert!(!hit_path(root, LogicalPoint { x: 15.0, y: 15.0 }).iter().any(|n| n.id == id));
        assert!(crate::layout::secure_submit::typable_secure_submit_targets(root).is_empty());
        lua.load("alpha:set(0.25)").exec().unwrap();
        pass(&mut scene).unwrap();
        let root = scene.surface("bar@TEST").unwrap();
        assert_eq!(root.children[0].mask_child().unwrap().id, id);
        let new = paint::build(root, 1.0, None);
        assert_ne!(old, new);
        assert!(!new.damage_since(&old, false, &[]).is_empty());
        lua.load("selected:set({ node = 'other' })").exec().unwrap();
        pass(&mut scene).unwrap();
        assert!(contains_node(scene.surface("bar@TEST").unwrap(), id));
        let before = paint::build(scene.surface("bar@TEST").unwrap(), 1.0, None);
        lua.load("kids:set({})").exec().unwrap();
        assert!(pass(&mut scene).unwrap_err().to_string().contains("no direct child"));
        assert_eq!(paint::build(scene.surface("bar@TEST").unwrap(), 1.0, None), before);
    }

    #[test]
    fn kept_solver_nodes_still_refresh_on_parent_flow_change_leaver_finish_and_injected_size() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r##"dir = state("dir", "vertical")
            drop_a = state("drop_a", false)
            box_w = state("box_w", 60)
            s = scroll("s")
            local rows = {}
            for i = 1, 20 do rows[i] = { id = "r" .. i } end
            local a = rect { id = "a", width = 120, height = 20, animate = { exit = { duration = 100, opacity = 0 } } }
            local b = rect { id = "b", width = 40, height = 20 }
            return panel { id = "bar", child = column { children = {
                list { width = 300, height = 100, direction = dir, items = { "x", "y" },
                    each = function(k) return rect { id = k, width = "fill", height = 20 } end },
                column { children = drop_a:map(function(gone) return gone and { b } or { a, b } end) },
                row { animate = { width = 100 }, children = { rect { width = box_w, height = 10 } } },
                list { width = 100, height = 40, scroll = s, items = rows, key = function(e) return e.id end,
                    each = function(e) return rect { width = 100, height = 20 } end },
            } } }"##,
        );
        let t0 = Instant::now();
        let run = |scene: &mut Scene, dt_ms: u64, code: &str| {
            lua.set_app_data(crate::lua::timer::SimClock(t0 + Duration::from_millis(dt_ms)));
            if !code.is_empty() {
                lua.load(code).exec().unwrap();
            }
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        };
        run(&mut scene, 0, "");
        let col = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(col.children[0].children[0].rect, LogicalRect { x: 0.0, y: 0.0, width: 300.0, height: 20.0 });
        assert_eq!(col.children[1].rect.width, 120.0);

        // Parent `dir` flip refreshes kept `fill` items; dropping `a` holds `120` until exit finishes.
        run(&mut scene, 0, r#"dir:set("horizontal"); drop_a:set(true); box_w:set(100)"#);
        let col = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(col.children[0].children[0].rect, LogicalRect { x: 0.0, y: 0.0, width: 150.0, height: 20.0 });
        assert_eq!(col.children[0].children[1].rect, LogicalRect { x: 150.0, y: 0.0, width: 150.0, height: 20.0 });
        assert_eq!(col.children[1].rect.width, 120.0, "active leaver holds container width");
        assert!(col.children[2].rect.width < 100.0, "injected width pins start at t=0: {:?}", col.children[2].rect);

        // Tick the content-sized tween to completion, then verify a pass unpins it cleanly and re-eases on shrink.
        let instances = [super::super::tests::instance_at(&surface, full())];
        scene.tick(&instances, &shaping, &lua, t0 + Duration::from_millis(50));
        assert!(scene.surface("bar@TEST").unwrap().children[0].children[2].rect.width > 60.0);
        scene.tick(&instances, &shaping, &lua, t0 + Duration::from_millis(100));
        run(&mut scene, 200, "");
        let col = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(col.children[1].rect.width, 40.0, "cleared leaver releases solver min_size");
        assert_eq!(col.children[2].rect.width, 100.0, "settled content-sized node unpins to solved width");
        run(&mut scene, 250, "box_w:set(10)");
        scene.tick(&instances, &shaping, &lua, t0 + Duration::from_millis(350));
        run(&mut scene, 400, "");
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].children[2].rect.width, 10.0);

        // Scrolling windowed list updates `room` and moves kept items cleanly.
        let s: mlua::AnyUserData = lua.globals().get("s").unwrap();
        crate::lua::signal::from_userdata(&s).unwrap().scroll_handle().unwrap().set_changed(Value::Number(120.0));
        run(&mut scene, 400, "");
        let win = &scene.surface("bar@TEST").unwrap().children[0].children[3];
        assert!(win.children[0].layout_style.window.0 > 0.0 && win.children.len() < 20);
        assert_eq!(win.children.last().unwrap().rect.y, 60.0);
    }
}
