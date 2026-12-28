use std::rc::Rc;
use std::time::Instant;

use mlua::Value;

use super::field::FieldDrafts;
use super::fit::fit_text_to_box;
use super::scroll::{ease_request, outruns_window, scroll_children, viewport};
use super::solver::{MainAxis, Measure, main_axis_of, taffy_failed};
use super::{LogicalSize, PreparedChild, PreparedNode, ResolvedNode, SubtreeMemo};
use crate::geometry::LogicalRect;
use crate::layout::node::{self, LayoutError};
use crate::lua::signal::CellId;
use crate::text::shaping::ShapingHandle;

/// Read-back for a skipped subtree (#155): pulls every solved rect back from taffy.
fn finish_kept(tree: &taffy::TaffyTree<Measure>, node: &mut ResolvedNode) -> Result<bool, LayoutError> {
    let layout = tree.layout(node.taffy.expect("kept subtree holds solver node")).map_err(taffy_failed)?;
    let (loc, sz) = (layout.location, layout.size);
    node.rect = LogicalRect { x: loc.x, y: loc.y, width: sz.width, height: sz.height };
    for child in &mut node.children {
        finish_kept(tree, child)?;
    }
    Ok(node.subtree.as_ref().is_some_and(|sub| sub.2))
}

/// Denylist for subtree skip eligibility (#155): any new per-node work in `prepare`, `resolve`, or
/// `finish` that depends on anything outside this node's cells must be excluded here.
///
/// ponytail: a layout-tween tick (`relayout_retained`) drops the memos of the nodes it rebuilds,
/// the tweening ones and their ancestors (it keeps the rest, #200), and each rebuilt interior level
/// sorts and allocates the union of its children's cells. Upgrade: share or flatten cell sets if
/// interior rebuilds show up in profiles.
fn build_subtree(node: &ResolvedNode, stamp: Option<u64>, boxed: bool, no_leavers: bool) -> Option<SubtreeMemo> {
    let stamp = stamp.filter(|_| {
        node.visible
            && no_leavers
            && !matches!(node.kind, "panel" | "window" | "popup" | "lock")
            && node.kind != "textfield"
            && !node.properties.contains_key("scroll")
            && !node.properties.contains_key("animate")
            && node.dissolve.is_none()
            && node.tweens.is_empty()
            && node.movement.is_none()
            && !matches!(
                &node.paint,
                Some(node::PaintStyle::Text { wrap, elide, .. })
                    if *wrap == node::Wrap::Word || *elide != node::Elide::None
            )
            && !matches!(&node.paint, Some(node::PaintStyle::Image { retain: true, transition: Some(_), .. }))
            && node.list_memo.as_deref().is_none_or(|l| l.window.is_none() && !l.keyless)
            && node.children.iter().all(|c| c.subtree.is_some())
    })?;
    let memo = node.resolve_memo.as_deref().filter(|m| !m.dropped)?;
    let list = node.list_memo.as_deref();
    if node.children.is_empty() && list.is_none() {
        return Some((stamp, Rc::clone(&memo.cells), boxed));
    }
    let mut all: Vec<CellId> = memo.cells.iter().copied().collect();
    if let Some(l) = list {
        all.extend_from_slice(&l.cells);
        l.items.iter().for_each(|i| all.extend_from_slice(&i.built));
    }
    node.children.iter().for_each(|c| all.extend_from_slice(&c.subtree.as_ref().expect("checked").1));
    all.sort_unstable();
    all.dedup();
    Some((stamp, Rc::from(all), boxed))
}

/// The second walk: solved geometry back out of the tree and into retained nodes.
///
/// taffy hands out a location relative to the parent's border box, the same frame `layout::paint`
/// and `layout::hit` already accumulate down, so the rect goes across untouched. Two things still
/// `scene`'s own happen here, both needing a size that only exists once the solve is done: a
/// scrolled container shifts its children, and an over-wide `text` is cut to the box it ended up
/// in. Also whether a glyph 0 went into its size: a text in it measured one (#125).
pub(super) fn finish(
    tree: &taffy::TaffyTree<Measure>,
    prepared: PreparedNode,
    (shaping, drafts, fonts): (&ShapingHandle, &FieldDrafts, (u64, u64)),
    now: Instant,
    subtree_stamp: Option<u64>,
) -> Result<(ResolvedNode, bool), LayoutError> {
    let PreparedNode {
        id,
        kind,
        allocated_axes,
        style,
        properties,
        mut paint,
        displayed_source,
        dissolve,
        taffy: taffy_id,
        children,
        frozen,
        mut tweens,
        move_spec,
        movement,
        prior_position,
        prior_size: _,
        leaving,
        mut list_memo,
        child_table,
        resolve_memo,
        site,
        scrolled: kept_scroll,
        field_top,
    } = prepared;
    let layout = tree.layout(taffy_id).map_err(taffy_failed)?;
    let size = LogicalSize { width: layout.size.width, height: layout.size.height };
    let (unconstrained_width, mut boxed) = match tree.get_node_context(taffy_id) {
        Some(Measure::Text { memo: Some((width, size, boxed)), .. }) => (width.is_none().then_some(size.width), *boxed),
        _ => (None, false),
    };
    let no_leavers = leaving.is_empty();

    // Frozen children come back as they were (see `prepare`): no scroll offset applied again to
    // rects that already carry one, no text refitted to a box that was not laid out.
    let (children, scrolled) = if style.visible {
        // Sized up front: a `Result` collect cannot, and grows by doubling, moving every node again.
        let mut built = Vec::with_capacity(children.len() + leaving.len());
        let windowed = list_memo.as_deref().is_some_and(node::ListMemo::windowed);
        let mut bits = Vec::with_capacity(if windowed { children.len() } else { 0 });
        for child in children {
            let (child, bit) = match child {
                PreparedChild::Built(child) => finish(tree, child, (shaping, drafts, fonts), now, subtree_stamp)?,
                PreparedChild::Kept(mut child) => {
                    let bit = finish_kept(tree, &mut child)?;
                    (child, bit)
                }
            };
            boxed |= bit;
            bits.extend(windowed.then_some(bit));
            built.push(child);
        }
        if let Some(memo) = list_memo.as_deref_mut()
            && let Some(axis) = main_axis_of(kind, &properties)?
        {
            let cross = if axis == MainAxis::Vertical { size.width } else { size.height };
            let lengths =
                built.iter().zip(bits).map(|(child, bit)| (child.in_flow().then(|| child.extent_on(axis)), bit));
            memo.measured(lengths, (viewport(&style, size, axis).0, cross, style.spacing), fonts);
        }

        // ADR-0069 decision 4.
        let scrolled = match main_axis_of(kind, &properties)? {
            Some(axis) if properties.contains_key("scroll") => {
                let memo = list_memo.as_deref();
                ease_request(kind, &properties, &style, size, axis, &built, &mut tweens, now, memo)?;
                scroll_children(&properties, &style, size, axis, &mut built, 0.0, memo)
            }
            None if kind == "textfield" => kept_scroll,
            _ => 0.0,
        };

        // After sizing, because the width it fits into is this node's own, and before the node is
        // built, because what it rewrites is the string the display list will carry.
        fit_text_to_box(&mut paint, (size.width - style.padding.horizontal()).max(0.0), unconstrained_width, shaping);

        // Last, so an exit paints over what took its place -- and after the scroll loop above, which
        // is why a leaving child keeps the offset it was dropped at rather than travelling with the
        // list.
        // ponytail: a scroll mid-exit drifts the leaver; upgrade: subtract its stored drop offset.
        built.extend(leaving);
        (built, scrolled)
    } else {
        (frozen, 0.0)
    };

    let mask_target = match &paint {
        Some(node::PaintStyle::Box { mask: Some(node::Mask { source: node::MaskSource::Node(id), .. }), .. }) => {
            let target = children.iter().find(|child| {
                !child.leaving && matches!(child.properties.get("id"), Some(mlua::Value::String(name)) if name.to_str().is_ok_and(|name| &*name == id))
            }).map(|child| child.id);
            if style.visible && target.is_none() {
                return Err(node::invalid("mask", format!("no direct child with id `{id}`")));
            }
            target
        }
        _ => None,
    };
    // A hidden field's rows are back at the top, so its anchor goes.
    let field_top = field_top.filter(|_| style.visible);
    let mut node = ResolvedNode {
        mask_target,
        allocated_axes,
        taffy: Some(taffy_id),
        id,
        kind,
        rect: LogicalRect { x: layout.location.x, y: layout.location.y, width: size.width, height: size.height },
        margin: style.margin,
        scrolled,
        visible: style.visible,
        opacity: style.opacity,
        z: style.z,
        transform: style.transform,
        compositor_blur: style.compositor_blur,
        layout_style: style,
        properties,
        paint,
        displayed_source,
        dissolve,
        children,
        tweens,
        move_spec,
        movement,
        leaving: false,
        list_memo,
        child_table,
        resolve_memo,
        subtree: None,
        site,
        field_top,
    };
    super::field::refit(&mut node, drafts, shaping, fonts.0);
    retarget_move(&mut node, prior_position, now);
    node.subtree = build_subtree(&node, subtree_stamp, boxed, no_leavers);
    // A window the pass came up short of builds again this turn (`Scene::read_by_lua`): the
    // viewport outgrew the one it was planned for, or its new items were shorter than estimated.
    if node.visible
        && node.list_memo.as_ref().is_some_and(|memo| memo.window.is_some())
        && let Some(axis) = main_axis_of(kind, &node.properties)?
    {
        let short = outruns_window(&node, axis);
        if let Some(memo) = node.list_memo.as_deref_mut() {
            memo.hid &= short;
        }
        if short
            && let Some(handle) = node::signal_at(&node.properties, "scroll").and_then(|scroll| scroll.scroll_handle())
        {
            handle.set_quiet(Value::Number(f64::from(node.scrolled)));
        }
    }
    Ok((node, boxed))
}

/// Compare solver positions before scroll rounds either rect; a scroll change stays immediate.
fn retarget_move(node: &mut ResolvedNode, prior_position: Option<(f32, f32)>, now: Instant) {
    let Some(spec) = node.move_spec.as_deref().copied().filter(|_| node.visible) else {
        node.movement = None;
        return;
    };
    let Some(prior) = prior_position else {
        return;
    };
    let delta = (prior.0 - node.rect.x, prior.1 - node.rect.y);
    if delta != (0.0, 0.0) {
        let offset = node.movement.as_ref().map_or((0.0, 0.0), |moving| moving.offset);
        let from = (delta.0 + offset.0, delta.1 + offset.1);
        node.movement = (from != (0.0, 0.0)).then(|| Box::new(super::MoveTween::new(from, spec, now)));
    }
}
