use std::time::{Duration, Instant};

use mlua::{Lua, Value};
use shared::debug;

use super::finish::finish;
use super::geometry::publish_geometry;
use super::pass::{prior_position, solve_instance};
use super::resolve::drop_injected_sizes;
use super::solver::{
    Measure, ParentFlow, hold_leavers, measure_for, new_solver_node, set_solver_children, solve, taffy_failed,
    taffy_style, update_solver_node,
};
use super::{LayoutStyle, LogicalSize, PreparedNode, ResolvedNode, Scene, close, open_span};
use crate::layout::instance::SurfaceInstance;
use crate::layout::node::{self, Dissolve, LayoutError, PaintStyle, SizeMode};
use crate::text::shaping::ShapingHandle;

/// Where a tick's relayouts spend themselves, for `--profile`. A paint-only tick is in none of
/// these, so `ms tick` less their sum is that path plus the geometry writes.
#[derive(Clone, Copy, Default)]
pub struct TickSplit {
    pub clone: Duration,
    pub prepare: Duration,
    pub solve: Duration,
}

impl Scene {
    /// Drained like [`Scene::take_resolve_split`].
    pub fn take_tick_split(&mut self) -> TickSplit {
        std::mem::take(&mut self.tick_split)
    }

    /// Advances the tweens of `instances` to `now` and lays the affected ones out again from their retained
    /// property maps, without running Lua (ADR-0145): the only Lua the retained walk touches is a
    /// plain table read. Returns the instances it advanced, which is what the caller owes the
    /// screen this frame. An instance whose relayout fails keeps its last tree and loses its
    /// tweens, so a failure is one log line and a snap rather than a log line per frame.
    ///
    /// A tree whose every running tween only changes what it paints skips the relayout entirely
    /// and is advanced where it stands ([`advance_paint_only`]). That is most of what a config
    /// animates -- a fade, a hover colour, a border lighting up -- and none of it can move a rect.
    pub fn tick<'a>(
        &mut self,
        instances: impl IntoIterator<Item = &'a SurfaceInstance>,
        shaping: &ShapingHandle,
        lua: &Lua,
        now: Instant,
    ) -> Vec<String> {
        // Animated edge tables can still run `__index` during parsing, so ticks share the pass budget.
        let budget = crate::lua::signal::LayoutPassBudget::enter(lua);
        self.sample_fonts(shaping);
        let mut relaid = Vec::new();
        for instance in instances {
            let key = instance.instance_id.as_str();
            let Some(retained) = self.surfaces.get_mut(key).filter(|tree| tree.animating()) else { continue };
            // Recorded before the advance, not after: the frame that ends a tween is the one that
            // shows its target, and by the time it has been written the tree is no longer
            // `animating`. Selecting afterwards would drop exactly that frame.
            relaid.push(key.to_string());
            if retained.tick_is_paint_only() {
                let advanced = advance_paint_only(retained, now, lua, &[], &mut Vec::new())
                    .and_then(|()| if budget.exceeded() { Err(LayoutError::PassBudgetExceeded) } else { Ok(()) });
                if let Err(err) = advanced {
                    debug!("{key}: advancing a paint-only tween failed, stopping it: {err}");
                    strip_tweens(retained, lua);
                }
                continue;
            }
            // A layout tween inside a box of fixed pixel size moves nothing outside it: those boxes
            // are solved alone and the rest advances as paint (ADR-0426).
            let mut boxes = Vec::new();
            if super::pass::keep_allowed()
                && let Some(solver) = self.solver_trees.get_mut(key)
                && fixed_boxes(solver, retained, &mut Vec::new(), &mut boxes)
            {
                let mut at = open_span();
                let fonts = (shaping, &self.field_drafts, (self.font_generation, self.restyles));
                let outcome = relayout_boxes(solver, retained, &boxes, fonts, lua, now)
                    .and_then(|done| if budget.exceeded() { Err(LayoutError::PassBudgetExceeded) } else { Ok(done) });
                close(&mut at, &mut self.tick_split.solve);
                match outcome {
                    Ok(true) => {
                        publish_ticked(retained, key, lua);
                        continue;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        debug!("{key}: relaying out a tween failed, snapping it: {err}");
                        strip_tweens(retained, lua);
                        // Holds styles `retained` does not: the next pass builds it again, as after
                        // a failed full relayout.
                        self.solver_trees.remove(key);
                        continue;
                    }
                }
            }
            // ponytail: the clone is the rollback. A relayout consumes the tree and can fail
            // partway: an animated edge table's `__index` can run during re-parse, and a tweened
            // value can be refused. About 18us on the 162-node `tick_cost` tree; an undo
            // path through `prepare_retained` and `finish` is the upgrade if it ever dominates.
            let mut at = open_span();
            let mut root = retained.clone();
            close(&mut at, &mut self.tick_split.clone);
            let mut solver = Scene::take_solver_tree(&mut self.solver_trees, key, [&mut root]);
            let outcome = relayout_retained(
                &mut solver,
                root,
                instance.available,
                (shaping, &self.field_drafts, (self.font_generation, self.restyles)),
                lua,
                now,
                &mut at,
                &mut self.tick_split,
            )
            .and_then(|tree| if budget.exceeded() { Err(LayoutError::PassBudgetExceeded) } else { Ok(tree) });
            match outcome {
                Ok(tree) => {
                    publish_ticked(&tree, key, lua);
                    self.solver_trees.insert(key.to_string(), solver);
                    *retained = tree;
                }
                Err(err) => {
                    debug!("{key}: relaying out a tween failed, snapping it: {err}");
                    strip_tweens(retained, lua);
                }
            }
        }
        if !relaid.is_empty() {
            self.publish_marks(lua);
        }
        relaid
    }
}

/// Geometry readers update when the tween settles (ADR-0131).
fn publish_ticked(tree: &ResolvedNode, key: &str, lua: &Lua) {
    if let Err(err) = publish_geometry(tree, 0.0, 0.0, lua, true, None) {
        debug!("{key}: writing a geometry signal failed: {err}");
    }
    if tree.tick_is_paint_only() {
        note_settled_geometry(tree, lua);
    }
}

/// Collects in `boxes`, as child-index paths, the outermost boxes of fixed pixel size below
/// `node` that hold its running layout tweens. Such a box keeps its size whatever its content does
/// (`taffy_style` gives it no shrink and no automatic minimum), so nothing outside it moves. False
/// when a layout tween has no such box, or the way to it passes a node whose layout reads its
/// descendants' extents (a scroll, a list) or one that moves or leaves.
///
/// ponytail: a box gaining `animate.move` before the surface's next full solve after a scoped tick
/// slides in from its margin, the taffy location a solve alone leaves (`prior_position`). Taffy
/// 0.16 has no public location setter; restoring it there is the upgrade if a config toggles `move`.
fn fixed_boxes(
    tree: &taffy::TaffyTree<Measure>,
    node: &ResolvedNode,
    path: &mut Vec<usize>,
    boxes: &mut Vec<Vec<usize>>,
) -> bool {
    if node.tick_is_paint_only() {
        return true;
    }
    let tweens = node.tweens.iter().any(|tween| !tween.resting && !node::is_paint_only(tween.property));
    // A moving box's taffy location is what its next `move` starts from, and a solve alone resets it.
    let moves = node.move_spec.is_some() || node.movement.is_some();
    if tweens || moves || node.leaving || node.list_memo.is_some() || node.properties.contains_key("scroll") {
        return false;
    }
    // The solver's size, not the declared one: `taffy_style` blanks a stretched pixel axis to `auto`.
    let fixed = node
        .taffy
        .and_then(|id| tree.style(id).ok())
        .is_some_and(|style| style.size.width.into_option().is_some() && style.size.height.into_option().is_some());
    if !path.is_empty() && fixed {
        boxes.push(path.clone());
        return true;
    }
    node.children.iter().enumerate().all(|(at, child)| {
        path.push(at);
        let held = fixed_boxes(tree, child, path, boxes);
        path.pop();
        held
    })
}

/// Relays out each of `boxes` as its own solver root at the size it holds, then advances the rest
/// of `root` as paint. A root's solve puts it at its margin; its ancestors stay dirty, so the next
/// full solve places it again, and its rect keeps the place it has. `Ok(false)` leaves `root` as it
/// was, for the full relayout: a box that came out another size. Every box is sized before any is
/// finished, since finishing writes scroll signals.
fn relayout_boxes(
    tree: &mut taffy::TaffyTree<Measure>,
    root: &mut ResolvedNode,
    boxes: &[Vec<usize>],
    fonts: (&ShapingHandle, &super::field::FieldDrafts, (u64, u64)),
    lua: &Lua,
    now: Instant,
) -> Result<bool, LayoutError> {
    let mut prepared = Vec::with_capacity(boxes.len());
    for path in boxes {
        let (last, up) = path.split_last().expect("a box is below the root");
        let parent = up.iter().fold(&*root, |node, &at| &node.children[at]);
        let boxed = &parent.children[*last];
        let flow = ParentFlow::of(parent.kind, &parent.properties, &parent.layout_style)?;
        let rect = boxed.rect;
        let ready = prepare_retained(tree, boxed.clone(), (flow, parent.scrolled), lua, now, false, false)?;
        // A clean box keeps its cached layout; only its location may be stale, and `rect` has it.
        if tree.dirty(ready.taffy).map_err(taffy_failed)? {
            solve(tree, ready.taffy, LogicalSize { width: rect.width, height: rect.height }, (fonts.0, fonts.1))?;
        }
        let size = tree.layout(ready.taffy).map_err(taffy_failed)?.size;
        if (size.width, size.height) != (rect.width, rect.height) {
            return Ok(false);
        }
        prepared.push((ready, rect));
    }
    // Before the boxes are written: a refused paint value then leaves them as they were.
    advance_paint_only(root, now, lua, boxes, &mut Vec::new())?;
    let mut solved = Vec::with_capacity(boxes.len());
    for (ready, rect) in prepared {
        let (mut node, _) = finish(tree, ready, fonts, now, None)?;
        (node.rect.x, node.rect.y) = (rect.x, rect.y);
        #[cfg(test)]
        tests::BOXES_SOLVED.set(tests::BOXES_SOLVED.get() + 1);
        solved.push(node);
    }
    for (path, node) in boxes.iter().zip(solved) {
        *path.iter().fold(&mut *root, |node, &at| &mut node.children[at]) = node;
    }
    Ok(true)
}

/// Every in-flow `geometry` rect under `node` as moved: the quiet ticks wrote them, and a reader
/// the last pass resolved has not seen the value they settled on. A windowed list the tween resized
/// owes the pass that places its room again (#150), once: a pass per tick would double their cost.
/// It writes no offset, which another holder of the signal may have clamped since.
/// ponytail: any running layout tween in the tree defers it, an endless one forever. Upgrade: a
/// flag down `prepare_retained` naming the tweens that move the list's cross length.
fn note_settled_geometry(node: &ResolvedNode, lua: &Lua) {
    if !node.in_flow() {
        return;
    }
    if let Some((id, _)) = node::signal_at(&node.properties, "geometry").and_then(|signal| signal.geometry_cell()) {
        crate::lua::signal::note_layout_changed(lua, id);
    }
    if node.list_memo.as_deref().is_some_and(|memo| memo.resized)
        && let Some(cell) = node::signal_at(&node.properties, "scroll").and_then(|scroll| scroll.cell_id())
    {
        crate::lua::signal::note_layout_changed(lua, cell);
    }
    node.children.iter().for_each(|child| note_settled_geometry(child, lua));
}

fn strip_tweens(node: &mut ResolvedNode, lua: &Lua) {
    // What a typed tween left on screen goes into the map before the tween, its only record, is dropped.
    if let Err(err) = sync_shown(node, lua) {
        debug!("tween strip: {err}");
    }
    node.tweens.clear();
    node.children.iter_mut().for_each(|child| strip_tweens(child, lua));
}

/// [`node::sync`] for a node's own map, copied only when a typed tween is ahead of it.
fn sync_shown(node: &mut ResolvedNode, lua: &Lua) -> Result<(), LayoutError> {
    if node.tweens.iter().all(|tween| tween.shown.is_none()) {
        return Ok(());
    }
    node::sync(&mut node.tweens, std::rc::Rc::make_mut(&mut node.properties), lua)
}

/// One instance laid out again from what it retained, its tweens advanced to `now`. The Lua-free
/// twin of `Scene::apply_one_instance` plus [`prepare`]: no signal is read, no item function
/// called, no id allocated; every node keeps its identity and its resolved values, and only the
/// properties a tween carries move.
///
/// [`prepare`]: super::pass::prepare
#[allow(clippy::too_many_arguments)]
fn relayout_retained(
    tree: &mut taffy::TaffyTree<Measure>,
    root: ResolvedNode,
    available: LogicalSize,
    fonts: (&ShapingHandle, &super::field::FieldDrafts, (u64, u64)),
    lua: &Lua,
    now: Instant,
    at: &mut Option<Instant>,
    split: &mut TickSplit,
) -> Result<ResolvedNode, LayoutError> {
    let prepared = prepare_retained(tree, root, (ParentFlow::Stack, 0.0), lua, now, false, false)?;
    close(at, &mut split.prepare);
    let solved = solve_instance(tree, prepared, available, fonts, now, None);
    close(at, &mut split.solve);
    solved
}

/// [`prepare`] over a retained tree: for a tick, and for a pass over a `list` item that would
/// build the same (ADR-0269). Unchanged nodes reuse their parsed style and solver node; animated
/// nodes update both, and a node with no solver node yet gets one. Hidden children stay frozen and
/// tweens advance without reconciliation.
///
/// [`prepare`]: super::pass::prepare
pub(super) fn prepare_retained(
    tree: &mut taffy::TaffyTree<Measure>,
    mut node: ResolvedNode,
    parent_flow: (ParentFlow, f32),
    lua: &Lua,
    now: Instant,
    move_on_solve: bool,
    thawing: bool,
) -> Result<PreparedNode, LayoutError> {
    let (parent_layout, _) = parent_flow;
    let prior_position = (move_on_solve && !thawing).then(|| prior_position(&node, tree, parent_flow)).flatten();
    let prior_size = (move_on_solve && !thawing).then_some((node.rect.width, node.rect.height));
    let old_scroll = node.scrolled;
    if thawing {
        node.movement = None;
    }
    if !move_on_solve && node.visible {
        node.movement.take_if(|movement| !movement.advance(now));
    }
    let changed = node.tweens.iter().any(|tween| !tween.resting);
    // Paint-only motion leaves the box as it was: the geometry parse and the solver node stand.
    let paint_only = node.tweens.iter().all(|tween| tween.resting || node::is_paint_only(tween.property));
    // Box geometry alone moves neither the paint nor any other field of the style (#200).
    let geometry = node.tweens.iter().all(|tween| tween.resting || GEOMETRY.contains(&tween.property));
    let painted = paints(&node.tweens);
    let samples = node::step(&mut node.tweens, &mut node.properties, now, lua, paint_only)?;
    // A tick keeps the size its running tween pins; a pass measures again.
    let injected =
        move_on_solve && node.resolve_memo.as_ref().is_some_and(|memo| drop_injected_sizes(&mut node.properties, memo));
    let relayout = injected || (changed && !paint_only);
    let refit = node.paint.as_ref().is_some_and(PaintStyle::text_was_fitted);
    let changed = changed || injected;
    let geometry = geometry && !injected;
    let style = if relayout {
        // The parse reads the map, which a typed sample has to reach first.
        node::commit(&mut node.tweens, &mut node.properties, samples, now, lua)?;
        sync_shown(&mut node, lua)?;
        if geometry {
            let mut style = std::rc::Rc::clone(&node.layout_style);
            reread_geometry(std::rc::Rc::make_mut(&mut style), &node.properties)?;
            #[cfg(test)]
            tests::GEOMETRY_REREADS.set(tests::GEOMETRY_REREADS.get() + 1);
            style
        } else {
            // A windowed list's room is its parent's to set, not a property's.
            std::rc::Rc::new(LayoutStyle { window: node.layout_style.window, ..LayoutStyle::parse(&node.properties)? })
        }
    } else {
        let mut style = std::rc::Rc::clone(&node.layout_style);
        if changed {
            let style = std::rc::Rc::make_mut(&mut style);
            reread(style, &mut node.paint, node.kind, &node.properties, painted && !refit, &samples)?;
        }
        node::commit(&mut node.tweens, &mut node.properties, samples, now, lua)?;
        style
    };
    let ResolvedNode {
        id,
        layout_style: _,
        taffy: old_taffy,
        kind,
        allocated_axes,
        properties,
        paint: old_paint,
        children,
        tweens,
        move_spec,
        movement,
        displayed_source,
        dissolve,
        list_memo,
        child_table,
        resolve_memo,
        site,
        field_top,
        ..
    } = node;
    let paint = if relayout && !geometry || refit { node::paint_style(kind, &properties)? } else { old_paint };
    let taffy_id = match old_taffy {
        Some(taffy_id) => {
            if relayout {
                let measure = measure_for(id, kind, paint.as_ref(), &properties, &style)?;
                update_solver_node(tree, taffy_id, kind, &properties, &style, parent_layout, measure)?;
            }
            taffy_id
        }
        None => {
            let measure = measure_for(id, kind, paint.as_ref(), &properties, &style)?;
            new_solver_node(tree, kind, &properties, &style, parent_layout, measure)?
        }
    };
    let node = PreparedNode {
        id,
        kind,
        allocated_axes,
        children: Vec::with_capacity(if style.visible { children.len() } else { 0 }),
        style,
        properties,
        paint,
        displayed_source,
        dissolve: advanced_dissolve(dissolve, now),
        taffy: taffy_id,
        frozen: children,
        tweens,
        move_spec,
        movement,
        prior_position,
        prior_size,
        leaving: Vec::new(),
        list_memo,
        child_table,
        resolve_memo,
        site,
        scrolled: old_scroll,
        field_top,
    };
    if !node.style.visible {
        return Ok(node);
    }
    prepare_retained_children(tree, node, (parent_layout, old_scroll), lua, now, move_on_solve, thawing)
}

/// The tweened properties [`reread_geometry`] reads: the box, and nothing paint reads.
const GEOMETRY: &[&str] =
    &["width", "height", "min_width", "max_width", "min_height", "max_height", "margin", "padding", "spacing"];

/// [`GEOMETRY`]'s fields of `style` read again from `properties`, as [`LayoutStyle::parse`] reads them.
fn reread_geometry(style: &mut LayoutStyle, properties: &node::PropMap) -> Result<(), LayoutError> {
    use node::fields::{common, flow};
    (style.width_mode, style.height_mode) = (common::width.read(properties)?, common::height.read(properties)?);
    (style.min_width, style.max_width) = (common::min_width.read(properties)?, common::max_width.read(properties)?);
    (style.min_height, style.max_height) = (common::min_height.read(properties)?, common::max_height.read(properties)?);
    (style.margin, style.padding) = (common::margin.read(properties)?, common::padding.read(properties)?);
    style.spacing = flow::spacing.read(properties)?;
    Ok(())
}

/// `node`'s retained children, in `frozen`, laid out again as they are.
fn prepare_retained_children(
    tree: &mut taffy::TaffyTree<Measure>,
    mut node: PreparedNode,
    parent_flow: (ParentFlow, f32),
    lua: &Lua,
    now: Instant,
    move_on_solve: bool,
    thawing: bool,
) -> Result<PreparedNode, LayoutError> {
    let (parent_layout, old_scroll) = parent_flow;
    let own_flow = ParentFlow::of(node.kind, &node.properties, &node.style)?;
    let had_leavers = node.frozen.iter().any(|child| child.leaving);
    for child in std::mem::take(&mut node.frozen) {
        if child.leaving {
            if let Some(child) = advance_leaving(child, now, lua)? {
                node.leaving.push(child);
            }
        } else if !move_on_solve
            && !thawing
            && super::pass::keep_allowed()
            && child.subtree.is_some()
            && child.taffy.is_some()
        {
            // #200: a tick keeps a subtree the pass could skip (#155); none of it tweens, and its
            // rects come back from the solve like any kept one's.
            #[cfg(test)]
            super::pass::tests::KEPT_SUBTREES.set(super::pass::tests::KEPT_SUBTREES.get() + 1);
            node.children.push(super::PreparedChild::Kept(child));
        } else {
            node.children.push(super::PreparedChild::Built(prepare_retained(
                tree,
                child,
                (own_flow, old_scroll),
                lua,
                now,
                move_on_solve,
                thawing,
            )?));
        }
    }
    if had_leavers {
        tree.set_style(node.taffy, taffy_style(node.kind, &node.properties, &node.style, parent_layout)?)
            .map_err(taffy_failed)?;
    }
    hold_leavers(tree, node.taffy, &node.style, node.allocated_axes, &node.leaving)?;
    set_solver_children(tree, node.taffy, &node.children)?;
    Ok(node)
}

/// A node's paint re-read from the values it now displays, keeping the text it was fitted to.
///
/// No pass measures a node this is called for, so the ellipsized prefix or the wrapped lines that
/// `finish` wrote still describe the box the node has. Everything else about the paint is
/// re-read like any other node's, which is what lets a tween move a label's `foreground` rather
/// than freeze it at the colour it last laid out with.
fn repainted_keeping_fitted_text(old: Option<PaintStyle>, fresh: Option<PaintStyle>) -> Option<PaintStyle> {
    match (old, fresh) {
        (Some(PaintStyle::Text { content, runs, elided, widest_line, face, .. }), Some(mut fresh)) => {
            if let PaintStyle::Text { content: c, runs: r, elided: e, widest_line: w, face: f, .. } = &mut fresh {
                // A line measured in another face (an exit tweening `font_size`) is left to paint to measure again.
                let widest_line = if *f == face { widest_line } else { None };
                (*c, *r, *e, *w) = (content, runs, elided, widest_line);
            }
            Some(fresh)
        }
        (_, fresh) => fresh,
    }
}

/// Whether a moving tween changes the paint through the map; the [`node::TYPED`] ones do not.
/// Taken before `node::step`, which updates the `resting` flags.
fn paints(tweens: &[node::Tween]) -> bool {
    tweens.iter().any(|tween| !tween.resting && !node::TYPED.contains(&tween.property))
}

/// `paint` re-read into `style` and `paint` when `painted`, then the typed `samples` written over
/// `style`. Every read runs before anything is assigned, so a refusal leaves both as they were.
fn reread(
    style: &mut LayoutStyle,
    paint: &mut Option<PaintStyle>,
    kind: &str,
    properties: &node::PropMap,
    painted: bool,
    samples: &[(&str, node::Animatable)],
) -> Result<(), LayoutError> {
    let fresh = painted.then(|| node::paint_style(kind, properties)).transpose()?;
    overlaid(style, samples)?;
    if let Some(fresh) = fresh {
        *paint = repainted_keeping_fitted_text(paint.take(), fresh);
    }
    Ok(())
}

/// `samples` in the parsed style, which is what its parser would read from the map once `to_value`
/// wrote them there. A sample of a shape the parser refuses (a keyframe list that mixes shapes)
/// is refused the same way, with nothing assigned.
fn overlaid(style: &mut LayoutStyle, samples: &[(&str, node::Animatable)]) -> Result<(), LayoutError> {
    use node::Animatable::{Effect, Fields, Number, Shadows};
    let (mut opacity, mut transform) = (style.opacity, style.transform);
    let (mut layers, mut levels) = (None, None);
    for (property, sample) in samples {
        match (*property, sample) {
            ("opacity", &Number(n)) => opacity = n,
            ("rotate", &Number(n)) => transform.rotate = n,
            ("scale", &Number(n)) => transform.scale = (n, n),
            ("scale", &Fields { values: [x, y, ..], .. }) => transform.scale = (x, y),
            ("translate", &Fields { values: [x, y, ..], .. }) => transform.translate = (x, y),
            ("origin", &Fields { values: [x, y, ..], .. }) => transform.origin = (x, y),
            ("shadows", Shadows(list)) => layers = Some(list),
            ("effect", Effect(list, _)) => levels = Some(list),
            _ => return Err(node::invalid(property, "a value of this shape cannot be tweened here")),
        }
    }
    if let Some(list) = layers {
        style.effect.set_shadows(list)?;
    }
    if let Some(list) = levels {
        style.effect.set_levels(list);
    }
    (style.opacity, style.transform) = (opacity, transform);
    Ok(())
}

/// One frame of a tree whose every running tween is paint-only, advanced where it stands.
///
/// [`relayout_retained`] answers one question -- what size is everything now -- and
/// `node::is_paint_only` is the set of properties that cannot change the answer. So this walks the
/// tree the tweens are already in, advances them, and re-derives the node's parsed state. No clone,
/// no solver tree, no measurement, and no geometry to publish, because no rect moved.
fn advance_paint_only(
    node: &mut ResolvedNode,
    now: Instant,
    lua: &Lua,
    solved: &[Vec<usize>],
    path: &mut Vec<usize>,
) -> Result<(), LayoutError> {
    // Frozen, tweens included (ADR-0124): `animating` does not count a hidden subtree, and
    // `tick_is_paint_only` passes over it for the same reason. A box `relayout_boxes` solved is done.
    if !node.visible || solved.contains(path) {
        return Ok(());
    }
    // Outside the tween gate below, and before it: a dissolve is the only motion on a node that
    // has no `animate` block at all, which is every `image` that declares one.
    node.dissolve = advanced_dissolve(node.dissolve.take(), now);
    node.movement.take_if(|movement| !movement.advance(now));
    // A played-out sequence rests on its last frame and moves nothing; `advance_scrolls` moves a scroll.
    if node.tweens.iter().any(|tween| !tween.resting && tween.property != "scroll") {
        advance_paint_only_node(node, now, lua)?;
    }
    for (at, child) in node.children.iter_mut().enumerate() {
        path.push(at);
        advance_paint_only(child, now, lua, solved, path)?;
        path.pop();
    }
    Ok(())
}

/// Advances a dissolve to `now` and drops it once it is over (ADR-0181). Unlike a tween it writes
/// nothing into the property map and cannot be refused, so it needs none of
/// [`advance_paint_only_node`]'s save-and-restore: the only thing it moves is a number
/// `layout::paint` reads.
pub(super) fn advanced_dissolve(dissolve: Option<Box<Dissolve>>, now: Instant) -> Option<Box<Dissolve>> {
    let mut dissolve = dissolve?;
    dissolve.advance(now).then_some(dissolve)
}

/// One node of [`advance_paint_only`], all-or-nothing.
///
/// `node::advance` writes into the retained map, and a value it writes can still be refused: a
/// spring overshoots its target, and the `opacity` field rejects anything outside `[0, 1]` rather than
/// clamping it (ADR-0068). A refused value left in the map would fail the next pass's re-read too,
/// turning one refused frame into a scene that stops updating. So the values about to move are
/// kept and put back on refusal, bounded by this node's tweens rather than its subtree's
/// properties. A typed tween writes nothing until the re-read has succeeded (`node::commit`), so a
/// refusal leaves its `shown` and the map on the last frame, which the strip then writes back.
fn advance_paint_only_node(node: &mut ResolvedNode, now: Instant, lua: &Lua) -> Result<(), LayoutError> {
    let restore: Vec<(&'static str, Value)> = node
        .tweens
        .iter()
        .filter(|tween| !tween.resting && !node::TYPED.contains(&tween.property))
        .filter_map(|tween| node.properties.get_key_value(tween.property))
        .map(|(property, value)| (*property, value.clone()))
        .collect();
    // Nothing is assigned to the node until every step has succeeded, so a refusal leaves its
    // `opacity`, `transform`, `effect` and `paint` describing the same frame its properties do.
    let painted = paints(&node.tweens);
    let advanced = node::step(&mut node.tweens, &mut node.properties, now, lua, true).and_then(|samples| {
        let style = std::rc::Rc::make_mut(&mut node.layout_style);
        reread(style, &mut node.paint, node.kind, &node.properties, painted, &samples)?;
        node::commit(&mut node.tweens, &mut node.properties, samples, now, lua)
    });
    match advanced {
        Ok(()) => {
            node.opacity = node.layout_style.opacity;
            node.transform = node.layout_style.transform;
            Ok(())
        }
        Err(err) => {
            for (property, value) in restore {
                std::rc::Rc::make_mut(&mut node.properties).insert(property, value);
            }
            Err(err)
        }
    }
}

/// One pass of a leaving node (ADR-0150): its tweens move, the paint and the box they name
/// follow, and the node is gone once nothing is in flight. Its subtree is frozen the way a hidden
/// node's is (ADR-0124).
// ponytail: no solver pass. A `width`/`height` in the exit block resizes the box the subtree is
// clipped to, it does not reflow the subtree; a leaving `text` keeps the string it was fitted to.
// A relayout under an absolute-positioned solver node is the upgrade if a config needs the reflow.
pub(super) fn advance_leaving(
    mut node: ResolvedNode,
    now: Instant,
    lua: &Lua,
) -> Result<Option<ResolvedNode>, LayoutError> {
    node::advance(&mut node.tweens, &mut node.properties, now, lua)?;
    node.dissolve = advanced_dissolve(node.dissolve.take(), now);
    if node.tweens.is_empty() {
        return Ok(None);
    }
    let style = LayoutStyle::parse(&node.properties)?;
    let fresh = node::paint_style(node.kind, &node.properties)?;
    node.paint = repainted_keeping_fitted_text(node.paint.take(), fresh);
    node.opacity = style.opacity;
    node.transform = style.transform;
    std::rc::Rc::make_mut(&mut node.layout_style).effect = style.effect;
    node.margin = style.margin;
    if let SizeMode::Pixels(width) = style.width_mode {
        node.rect.width = width;
    }
    if let SizeMode::Pixels(height) = style.height_mode {
        node.rect.height = height;
    }
    Ok(Some(node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::scene::tests::{applied, apply_at, full, instance_at, surface_from};

    thread_local! {
        /// Styles a tick updated through [`reread_geometry`] rather than a full parse, on this thread (#200).
        pub(super) static GEOMETRY_REREADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Fixed boxes a tick solved alone ([`relayout_boxes`]), on this thread.
        pub(super) static BOXES_SOLVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    use crate::layout::scene::*;

    /// A panel whose child's `width` follows `state("w")` and eases over 100 ms. Returns the
    /// scene, the Lua state and the surface, applied once at `40`.
    fn animated_width(easing: &str) -> (Scene, mlua::Lua, VirtualNode) {
        let (scene, lua, _shaping, surface) = applied(&format!(
            r#"panel {{ id = "bar", child = rect {{ width = state("w", 40), height = 20,
                animate = {{ width = {{ duration = 100, easing = "{easing}" }} }} }} }}"#
        ));
        (scene, lua, surface)
    }

    fn child_width(scene: &Scene) -> f32 {
        scene.surface("bar@TEST").unwrap().children[0].rect.width
    }

    fn child_tween(scene: &Scene) -> Tween {
        scene.surface("bar@TEST").unwrap().children[0].tweens[0].clone()
    }

    #[test]
    fn a_content_sized_width_and_height_ease_between_measured_sizes_and_move_their_parent() {
        // The pill resolves nothing: its content change reaches it only through layout. The
        // explicit-width rect inside it must keep its own `width`.
        let (mut scene, lua, shaping, surface) = applied(
            r#"panel { id = "bar", child = column {
                animate = { width = { duration = 100, easing = "linear" },
                            height = { duration = 100, easing = "linear" } },
                children = {
                    rect { width = state("w", 40), height = state("h", 20) },
                    rect { width = 30, height = 5, animate = { width = { duration = 100, easing = "linear" } } },
                } } }"#,
        );
        let instances = [instance_at(&surface, full())];
        let layout = |scene: &Scene| {
            let root = scene.surface("bar@TEST").unwrap();
            let pill = &root.children[0];
            (pill.rect.width, pill.rect.height, root.rect.width, pill.children[1].rect.width)
        };
        let ms = std::time::Duration::from_millis;
        assert_eq!(layout(&scene), (40.0, 25.0, 40.0, 30.0));
        assert!(!scene.surface("bar@TEST").unwrap().animating(), "a first layout is taken as it is");

        lua.load(r#"state("w", 40):set(90) state("h", 20):set(60)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(layout(&scene), (40.0, 25.0, 40.0, 30.0), "the pass starts from the size on screen");
        // An unrelated pass keeps the run.
        let started = child_tween(&scene).started;
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(child_tween(&scene).started, started);
        scene.tick(&instances, &shaping, &lua, started + ms(50));
        assert_eq!(layout(&scene), (65.0, 45.0, 65.0, 30.0), "the parent follows the eased box");

        // A new size starts from where the pill is.
        lua.load(r#"state("w", 40):set(140)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let retargeted = child_tween(&scene);
        assert_eq!((retargeted.from, retargeted.to), (node::Animatable::Number(65.0), node::Animatable::Number(140.0)));

        scene.tick(&instances, &shaping, &lua, retargeted.started + ms(100));
        assert_eq!(layout(&scene), (140.0, 65.0, 140.0, 30.0));
        assert!(!scene.surface("bar@TEST").unwrap().animating());

        // Settled, the pill follows its content again instead of holding the last eased size,
        // and reversing mid-flight eases both axes from their sizes on screen to the new target.
        lua.load(r#"state("w", 40):set(60) state("h", 20):set(20)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(layout(&scene), (140.0, 65.0, 140.0, 30.0));
        assert!(scene.surface("bar@TEST").unwrap().animating());
        let started = child_tween(&scene).started;
        scene.tick(&instances, &shaping, &lua, started + ms(50));
        assert_eq!(layout(&scene), (100.0, 45.0, 100.0, 30.0));

        lua.load(r#"state("w", 40):set(140) state("h", 20):set(60)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(layout(&scene), (100.0, 45.0, 100.0, 30.0));
        let reversed = child_tween(&scene).started;
        scene.tick(&instances, &shaping, &lua, reversed + ms(50));
        assert_eq!(layout(&scene), (120.0, 55.0, 120.0, 30.0));
        scene.tick(&instances, &shaping, &lua, reversed + ms(100));
        assert_eq!(layout(&scene), (140.0, 65.0, 140.0, 30.0));
        assert!(!scene.surface("bar@TEST").unwrap().animating());
    }

    /// Found live: a pass landing between two frames of a child's height tween measured the child
    /// a little past the size on screen, so the card around it started its own run to that size and
    /// pinned there, clipping the child, until the child settled.
    #[test]
    fn a_content_sized_parent_follows_a_childs_running_tween_through_a_pass_between_frames() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"panel { id = "bar", child = column {
                animate = { height = { duration = 100, easing = "linear" } },
                children = { rect { width = 10, height = state("h", 0),
                    animate = { height = { duration = 100, easing = "linear" } } } } } }"#,
        );
        let instances = [instance_at(&surface, full())];
        let heights = |scene: &Scene| {
            let card = &scene.surface("bar@TEST").unwrap().children[0];
            (card.rect.height, card.children[0].rect.height)
        };
        let apply =
            |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        apply(&mut scene);
        lua.load(r#"state("h", 0):set(100)"#).exec().unwrap();
        apply(&mut scene);
        let started = scene.surface("bar@TEST").unwrap().children[0].children[0].tweens[0].started;
        apply(&mut scene);
        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50));
        assert_eq!(heights(&scene), (50.0, 50.0), "the card grows with the child, not after it");
    }

    #[test]
    fn a_keyed_sibling_moves_from_its_painted_position_and_an_exit_freezes_mid_move() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r##"local a = rect { id = "a", width = 10, height = 10, background = "#ff0000" }
               local b = rect { id = "b", width = 10, height = 10, background = "#00ff00",
                   animate = { move = { duration = 100, easing = "linear" },
                               exit = { duration = 100, easing = "linear", opacity = 0 } } }
               local c = rect { id = "c", width = 10, height = 10, background = "#0000ff",
                   animate = { move = { duration = 100, easing = "linear" } } }
               return panel { id = "bar", child = row { width = 100, height = 10,
                   children = state("kids", { a, b, c }) } }"##,
        );
        let instances = [instance_at(&surface, full())];
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        lua.load(r#"local k = state("kids", {}):get(); state("kids", {}):set({ k[2], k[3] })"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!((row.children[0].rect.x, row.children[1].rect.x), (0.0, 10.0));
        assert_eq!(
            (row.children[0].movement.as_ref().unwrap().offset.0, row.children[1].movement.as_ref().unwrap().offset.0),
            (10.0, 10.0)
        );
        let started = row.children[0].movement.as_ref().unwrap().started;
        scene.tick(&instances, &shaping, &lua, started + Duration::from_millis(50));
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(
            (row.children[0].movement.as_ref().unwrap().offset.0, row.children[1].movement.as_ref().unwrap().offset.0),
            (5.0, 5.0)
        );

        lua.load(r#"local k = state("kids", {}):get(); state("kids", {}):set({ k[2] })"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(row.children[0].rect.x, 0.0);
        assert_eq!(row.children[0].movement.as_ref().unwrap().offset.0, 15.0, "c retargets from its painted x=15");
        assert!(row.children[1].leaving);
        assert_eq!(row.children[1].rect.x, 5.0, "b exits from its painted x=5");
        assert!(row.children[1].movement.is_none());
        let path = crate::layout::hit::hit_path(
            scene.surface("bar@TEST").unwrap(),
            crate::geometry::LogicalPoint { x: 17.0, y: 5.0 },
        );
        assert_eq!(path.last().map(|node| node.id), Some(row.children[0].id));
        scene.tick(
            &instances,
            &shaping,
            &lua,
            row.children[0].movement.as_ref().unwrap().started + Duration::from_millis(100),
        );
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert!(row.children[0].movement.is_none());
        assert_eq!(row.children[0].rect.x, 0.0);
        assert!(!scene.surface("bar@TEST").unwrap().animating());
    }

    #[test]
    fn a_layout_tween_tick_does_not_start_a_siblings_move() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"return panel { id = "bar", child = row { width = 100, children = {
                rect { width = state("w", 10), height = 10,
                       animate = { width = { duration = 100, easing = "linear" } } },
                rect { width = 10, height = 10, animate = { move = 100 } } } } }"#,
        );
        let instances = [instance_at(&surface, full())];
        lua.load(r#"state("w", 10):set(20)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert!(row.children[1].movement.is_none());
        let started = row.children[0].tweens[0].started;
        scene.tick(&instances, &shaping, &lua, started + Duration::from_millis(50));
        let sibling = &scene.surface("bar@TEST").unwrap().children[0].children[1];
        assert_eq!(sibling.rect.x, 15.0);
        assert!(sibling.movement.is_none());
    }

    #[test]
    fn path_commands_tween_between_shapes_with_the_same_ops() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"local on = state("on", false)
            return panel { id = "bar", child = path { width = 20, height = 20, fill = "#ffffff",
                stroke = on:map(function(o) return o and "#ffffff" or "#000000" end),
                stroke_width = on:map(function(o) return o and 4 or 2 end),
                commands = on:map(function(o) return {{ op = "A", points = { 10, 10, o and 8 or 2, 0, 360 } }} end),
                trim_end = on:map(function(o) return o and 0 or 1 end),
                taper_end = on:map(function(o) return o and 20 or 0 end),
                stroke_dash = { 4 }, stroke_dash_offset = on:map(function(o) return o and 8 or 0 end),
                animate = { commands = { duration = 100 }, stroke = { duration = 100 },
                            stroke_width = { duration = 100 }, trim_end = { duration = 100 },
                            taper_end = { duration = 100 }, stroke_dash_offset = { duration = 100 } } } }"##,
        );
        lua.load(r#"state("on", false):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!(scene.surface("bar@TEST").unwrap().tick_is_paint_only(), "a path's paint asks the solver nothing");
        let started = child_tween(&scene).started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));
        let Some(node::PaintStyle::Path(path)) = &scene.surface("bar@TEST").unwrap().children[0].paint else {
            panic!("a path paints");
        };
        assert_eq!(path.commands.points, [10.0, 10.0, 5.0, 0.0, 360.0], "halfway is the midpoint radius");
        assert_eq!(path.stroke_width, 3.0);
        assert_eq!(path.trim, (0.0, 0.5));
        assert_eq!(path.taper, (0.0, 10.0));
        assert_eq!(path.dash.offset, 4.0);
        let Some(node::Fill::Color(stroke)) = path.stroke else { panic!("a colour stroke, got {:?}", path.stroke) };
        assert!(stroke.r > 0.1 && stroke.r < 0.9, "the stroke is between black and white, got {}", stroke.r);
    }

    #[test]
    fn a_changed_target_starts_a_tween_from_the_value_on_screen_and_a_tick_carries_it() {
        // ADR-0145: the pass that sees `90` lays out `40` and a tween; the ticks do the rest
        // without Lua.
        let (mut scene, lua, surface) = animated_width("linear");
        let shaping = ShapingHandle::spawn();
        assert_eq!(child_width(&scene), 40.0);
        assert!(!scene.surface("bar@TEST").unwrap().animating(), "a first value is taken as it is");

        lua.load(r#"state("w", 40):set(90)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!((child_width(&scene) - 40.0).abs() < 0.5, "the pass paints from where the node was");
        let tween = child_tween(&scene);
        assert_eq!(tween.to, node::Animatable::Number(90.0));

        let instances = [instance_at(&surface, full())];
        assert!(
            !scene.tick(&instances, &shaping, &lua, tween.started + std::time::Duration::from_millis(50)).is_empty()
        );
        assert_eq!(child_width(&scene), 65.0, "halfway through a linear tween is the midpoint");
        assert!(scene.surface("bar@TEST").unwrap().animating());

        scene.tick(&instances, &shaping, &lua, tween.started + std::time::Duration::from_millis(100));
        assert_eq!(child_width(&scene), 90.0);
        assert!(!scene.surface("bar@TEST").unwrap().animating(), "an arrived tween is dropped");
        assert!(scene.solver_trees.contains_key("bar@TEST"), "the next pass starts from the settled tree");
        assert!(scene.tick(&instances, &shaping, &lua, tween.started + std::time::Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn growing_parent_reveals_text_again_on_cached_layout_ticks() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"return panel { id = "bar", child = rect { width = state("w", 30), height = 20,
                animate = { width = { duration = 100, easing = "linear" } },
                children = { text { width = "fill", content = "A long message that should expand", elide = "end" } } } }"#,
        );
        lua.load(r#"state("w", 30):set(300)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let shown =
            |scene: &Scene| match scene.surface("bar@TEST").unwrap().children[0].children[0].paint.as_ref().unwrap() {
                PaintStyle::Text { content, .. } => content.len(),
                other => panic!("{other:?}"),
            };
        let initial = shown(&scene);
        let started = scene.surface("bar@TEST").unwrap().children[0].tweens[0].started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(100));
        assert!(shown(&scene) > initial);
    }

    #[test]
    fn only_the_tick_that_settles_owes_its_geometry_readers_a_pass() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"return panel { id = "bar", child = rect { width = state("w", 40), height = 20, geometry = geometry("g"),
                animate = { width = { duration = 100, easing = "linear" } } } }"#,
        );
        lua.load(r#"state("w", 40):set(90)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        crate::lua::signal::take_layout_changed(&lua);
        let started = child_tween(&scene).started;
        let instances = [instance_at(&surface, full())];

        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50));
        assert!(crate::lua::signal::take_layout_changed(&lua).is_empty(), "a mid-tween frame is quiet");
        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(100));
        assert_eq!(crate::lua::signal::take_layout_changed(&lua).len(), 1, "the settling frame is not");
        let rect: mlua::Table = lua.load(r#"return geometry("g"):get()"#).eval().unwrap();
        assert_eq!(rect.get::<f32>("width").unwrap(), 90.0);
    }

    #[test]
    fn a_tween_frozen_under_a_hidden_ancestor_does_not_keep_asking_for_frames() {
        // The closed-picker stall: hidden subtrees are never advanced, so a tween caught inside
        // one must not count, or the frame-callback chain runs until the picker opens again.
        let (mut scene, lua, shaping, surface) = applied(
            r#"panel { id = "bar", child = column { visible = state("open", true), children = {
                    rect { width = state("w", 40), height = 10, animate = { width = 100 } } } } }"#,
        );
        let idle = |scene: &Scene| !scene.surface("bar@TEST").unwrap().needs_frames(Instant::now(), &mut None, None);
        assert!(idle(&scene), "a settled tree asks for no frames");
        lua.load(r#"state("w", 40):set(90)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!(!idle(&scene), "a running tween does");
        lua.load(r#"state("open", true):set(false)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!(!scene.surface("bar@TEST").unwrap().animating());
        assert!(scene.tick(&[instance_at(&surface, full())], &shaping, &lua, Instant::now()).is_empty());
        assert!(idle(&scene), "nor does a tween frozen under a hidden ancestor");

        lua.load(r#"state("open", true):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let thawed = &scene.surface("bar@TEST").unwrap().children[0].children[0];
        assert!(thawed.tweens.is_empty() || thawed.rect.width < 90.0, "the thaw settles or resumes, never stalls");
    }

    /// A spinner left running at `opacity = 0` drew nothing and still took every frame.
    #[test]
    fn an_endless_tween_nobody_sees_asks_for_no_frames_until_it_shows() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"panel { id = "bar", child = rect { opacity = state("o", 0), width = 40, height = 40, children = {
                    rect { width = 10, height = 10,
                           animate = { rotate = { duration = 100, loops = "infinite", keyframes = { 0, 360 } } } } } } }"#,
        );
        let wants = |scene: &Scene| scene.surface("bar@TEST").unwrap().needs_frames(Instant::now(), &mut None, None);
        assert!(!wants(&scene), "nothing shows");
        lua.load(r#"state("o", 0):set(1)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert!(wants(&scene), "it shows, so it spins");
    }

    #[test]
    fn a_new_node_with_a_from_enters_from_it_and_an_edge_table_tweens_per_edge() {
        // ADR-0146: `from` is the entry animation; the margin table eases edge by edge.
        let (mut scene, lua, shaping, surface) = applied(
            r#"return panel { id = "bar", child = rect { width = 10, height = 10,
                margin = state("m", { left = 0 }), opacity = 1,
                animate = { opacity = { duration = 100, from = 0 },
                            margin = { duration = 100, easing = "linear", from = { left = 40 } } } } }"#,
        );
        let child = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(child.opacity, 0.0, "a first value starts at `from`, not at the target");
        assert_eq!(child.rect.x, 40.0);
        let started = child.tweens[0].started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));
        let child = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(child.rect.x, 20.0, "halfway along a linear edge tween");
        assert!((child.opacity - 0.5).abs() < 0.01, "got {}", child.opacity);
    }

    /// A nested signal's change is a new target for the whole table, eased from the value on screen.
    #[test]
    fn a_nested_margin_edge_changed_mid_tween_eases_on_from_where_it_is() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"return panel { id = "bar", child = rect { width = 10, height = 10,
                margin = { left = state("l", 0) }, animate = { margin = { duration = 100, easing = "linear" } } } }"#,
        );
        let halfway = |scene: &mut Scene, value: i32| {
            lua.load(format!(r#"state("l", 0):set({value})"#)).exec().unwrap();
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            let started = scene.surface("bar@TEST").unwrap().children[0].tweens[0].started;
            scene.tick(
                &[instance_at(&surface, full())],
                &shaping,
                &lua,
                started + std::time::Duration::from_millis(50),
            );
            scene.surface("bar@TEST").unwrap().children[0].rect.x
        };
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(halfway(&mut scene, 40), 20.0);
        assert_eq!(halfway(&mut scene, 80), 50.0, "from 20 on screen, not from 0 or 40");
    }

    /// A leaving `text` is not relaid out, so it keeps the string it was fitted to -- but its
    /// colour is paint, not layout, and freezing the whole of its paint left a label unable to
    /// fade on the way out while every other node could.
    #[test]
    fn a_leaving_text_animates_its_colour_while_keeping_the_string_it_was_fitted_to() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        // Elided on purpose: the fitted string differs from the one the config wrote, so a paint
        // re-read that forgot to carry it would hand back the whole untruncated message.
        let source = "a long message that will not fit";
        let (lua, surface) = surface_from(
            r##"local label = text { id = "label", width = 60, font_size = 14, elide = "end",
                   content = "a long message that will not fit", foreground = "#000000",
                   animate = { exit = { duration = 100, easing = "linear", foreground = "#ff0000", font_size = 28 } } }
               local short = text { id = "short", width = 60, font_size = 14, content = "ok",
                   animate = { exit = { duration = 100, easing = "linear", font_size = 28 } } }
               return panel { id = "bar", child = row { children = state("kids", { label, short }) } }"##,
        );
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        lua.load(r#"state("kids", {}):set({})"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();

        let leaver = &scene.surface("bar@TEST").unwrap().children[0].children[0];
        assert!(leaver.leaving, "the label is on its way out");
        let started = leaver.tweens[0].started;
        let instances = [instance_at(&surface, full())];
        assert!(!scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50)).is_empty());

        let leaver = &scene.surface("bar@TEST").unwrap().children[0].children[0];
        let Some(PaintStyle::Text { content, runs, face, color, widest_line, .. }) = leaver.paint.as_ref() else {
            panic!("{leaver:?}")
        };
        assert!(content.ends_with('\u{2026}'), "still the string it was fitted to, got {content:?}");
        // Grown past the size it was measured at, the line has no sideways ink room (#169). An elided
        // line's width is left to paint (#197), which measures it this way.
        let widest = widest_line.unwrap_or_else(|| {
            let lines = shaping.shape_lines(content, &node::font_runs(runs), face, None);
            lines.iter().fold(0.0, |widest, (_, line)| line.width.max(widest))
        });
        assert!(widest > leaver.rect.width, "{widest} in {}", leaver.rect.width);
        assert_ne!(&**content, source, "not the one the config wrote, re-read from the properties");
        assert!((color.r - 0.5).abs() < 0.05 && color.g < 0.05, "halfway to red, got {color:?}");
        // An uncut label's width was measured at 14 px: a leaver now drawn at 21 px drops it for paint to measure.
        let short = &scene.surface("bar@TEST").unwrap().children[0].children[1];
        assert!(matches!(short.paint, Some(PaintStyle::Text { widest_line: None, .. })), "{:?}", short.paint);
    }

    /// ADR-0150: a child the tree drops stays as a leaving node while its exit tweens run, out of
    /// flow and out of reach, painted after its live siblings; one with no exit block is gone at
    /// once; the pass that finds nothing in flight drops it.
    #[test]
    fn a_dropped_child_with_an_exit_block_leaves_over_its_tweens_and_one_without_is_gone_at_once() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"local a = rect { id = "a", width = 10, height = 10, background = "#ff0000",
                   children = { rect { id = "inner", width = 4, height = 4, background = "#ffffff" } },
                   animate = { exit = { duration = 100, easing = "linear", opacity = 0, translate = { y = 8 } } } }
               local b = rect { id = "b", width = 10, height = 10, background = "#00ff00" }
               local c = rect { id = "c", width = 10, height = 10, background = "#0000ff" }
               return panel { id = "bar", child = row { spacing = 0, children = state("kids", { a, b, c }) } }"##,
        );
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(row.children.len(), 3);
        let a_id = row.children[0].id;

        lua.load(r#"local k = state("kids", {}):get(); state("kids", {}):set({ k[3] })"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        let ids: Vec<String> =
            row.children.iter().map(|c| node::fields::common::id.read(&c.properties).unwrap().unwrap()).collect();
        assert_eq!(ids, ["c", "a"], "b had no exit block; a leaves after the live child");
        let (c, a) = (&row.children[0], &row.children[1]);
        assert_eq!(c.rect.x, 0.0, "the flow closed over the leaver's slot at once");
        assert!(a.leaving && a.id == a_id && a.rect.x == 0.0, "a keeps its identity and its last rect");
        // "Out of reach" includes the question a held draft asks of the tree it was typed into
        // (ADR-0108). A leaver is back among `children` so it paints, and answering that question
        // from there would keep a removed textfield focused: keys would still reach a node the
        // tree has already dropped, and its `on_submit` would run for a card that is gone.
        assert!(!crate::layout::hit::contains_node(row, a_id), "a leaving node is no longer in the tree");
        // The whole subtree goes with it. `inner` never left on its own account -- it is only
        // under something that did -- so a check that read one `leaving` flag would still find it.
        let inner = &a.children[0];
        assert!(!inner.leaving, "the child is not itself a leaver");
        assert!(!crate::layout::hit::contains_node(row, inner.id), "and it is out of reach under one");
        assert!(crate::layout::hit::contains_node(row, c.id), "its live sibling still is");
        assert_eq!(a.opacity, 1.0, "an absent opacity departs from 1");
        assert_eq!(row.rect.width, 10.0, "a leaving child takes no room");

        let started = a.tweens[0].started;
        let instances = [instance_at(&surface, full())];
        assert!(!scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50)).is_empty());
        let a = &scene.surface("bar@TEST").unwrap().children[0].children[1];
        assert!((a.opacity - 0.5).abs() < 0.01 && a.transform.translate == (0.0, 4.0), "halfway out: {a:?}");
        let root = scene.surface("bar@TEST").unwrap();
        let path = crate::layout::hit::hit_path(root, crate::geometry::LogicalPoint { x: 5.0, y: 5.0 });
        assert_eq!(path.last().map(|n| n.id), Some(root.children[0].children[0].id), "the pointer lands on c, under a");

        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(100));
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].children.len(), 1, "a is gone");
        assert!(!scene.surface("bar@TEST").unwrap().animating());
    }

    /// A lone leaver in a content-sized parent: the parent holds the leaver's last rect for the
    /// exit, so neither it nor the surface collapses to 0x0 and clips the exit away, then lets go.
    #[test]
    fn a_content_sized_parent_holds_its_lone_leavers_rect_until_the_exit_ends() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"local card = rect { id = "card", width = 40, height = 20, margin = { bottom = 2 },
                   animate = { exit = { duration = 100, easing = "linear", opacity = 0 } } }
               return panel { id = "bar", child = column { padding = 4, children = state("kids", { card }) } }"##,
        );

        lua.load(r#"state("kids", {}):set({})"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let column = &scene.surface("bar@TEST").unwrap().children[0];
        assert!(column.children[0].leaving);
        assert_eq!((column.rect.width, column.rect.height), (48.0, 30.0), "4 + 40 + 4 by 4 + 20 + 2 + 4");

        let started = column.children[0].tweens[0].started;
        let instances = [instance_at(&surface, full())];
        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50));
        let column = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!((column.rect.width, column.rect.height), (48.0, 30.0), "held through the exit");

        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(100));
        let column = &scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!((column.rect.width, column.rect.height), (8.0, 8.0), "only its padding once the card is gone");
    }

    /// ADR-0152: an endless sequence drives its property between passes and keeps asking for
    /// frames; a counted one plays out, rests on its last frame, and is not started again by a
    /// pass that resolves for some unrelated reason.
    #[test]
    fn a_counted_sequence_rests_when_it_is_done_and_an_endless_one_never_does() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"return panel { id = "bar", child = row { spacing = 0, children = {
                   rect { id = "pulse", width = 10, height = 10, background = "#ff0000", opacity = 1,
                     animate = { opacity = { duration = 100, easing = "linear", loops = "infinite",
                                             keyframes = { 1, 0.2, 1 } } } },
                   rect { id = "flash", width = state("w", 10), height = 10, background = "#00ff00", opacity = 1,
                     animate = { opacity = { duration = 100, easing = "linear", loops = 1,
                                             keyframes = { 1, 0 } } } } } } }"##,
        );
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        let (pulse, flash) = (&row.children[0], &row.children[1]);
        assert_eq!(pulse.opacity, 1.0, "both start on their first frame, not on the resolved value");
        assert_eq!(flash.opacity, 1.0);
        let started = pulse.tweens[0].started;
        let instances = [instance_at(&surface, full())];

        assert!(!scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50)).is_empty());
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        assert!((row.children[0].opacity - 0.6).abs() < 0.01, "halfway down the pulse");
        assert!((row.children[1].opacity - 0.5).abs() < 0.01, "halfway through the flash");

        // Past the counted one's single loop: it rests, the endless one carries on wrapping.
        assert!(!scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(250)).is_empty());
        let root = scene.surface("bar@TEST").unwrap();
        let (pulse, flash) = (&root.children[0].children[0], &root.children[0].children[1]);
        assert!((pulse.opacity - 0.6).abs() < 0.01, "a quarter of the way round again");
        assert_eq!(flash.opacity, 0.0, "resting on its last frame");
        assert!(flash.tweens[0].resting && !pulse.tweens[0].resting);
        assert!(root.animating(), "the endless one still wants frames");

        // A pass for something else entirely must not restart the run that finished. What proves
        // that is the run's own start instant: `apply` reads the real clock while the ticks above
        // are told a time, so an opacity a wall-clock `at` would compute says nothing here.
        //
        // `resting` is not asserted alongside it, because a pass re-derives it against the clock
        // it ran on rather than carrying the flag the last tick left. Under this test's two
        // clocks those disagree -- the ticks are 250ms in, the pass is microseconds in -- while in
        // a live shell both read the same monotonic clock and a counted sequence that is done
        // stays done. Carrying the flag instead is what left a re-delayed sequence resting so
        // hard that `animating` never asked for the frame that would start it.
        let began = flash.tweens[0].started;
        lua.load(r#"state("w", 10):set(20)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let flash = &scene.surface("bar@TEST").unwrap().children[0].children[1];
        assert_eq!(flash.rect.width, 20.0, "the pass did land");
        assert_eq!(flash.tweens[0].started, began, "the same run, not a new one");
    }

    /// The paint-only tick has to leave a tree indistinguishable from the relayout it replaces,
    /// including the values a `text` node paints, and it has to name the instance it advanced so
    /// the poll loop knows which surface to repaint.
    #[test]
    fn a_paint_only_tick_moves_the_same_values_a_relayout_would_and_names_its_instance() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"local lit = state("lit", false)
            return panel { id = "bar", child = row { width = 100, height = 20, children = {
              rect { width = 10, height = 10,
                     background = lit:map(function(o) return o and "#ffffff" or "#000000" end),
                     opacity = lit:map(function(o) return o and 1 or 0.2 end),
                     animate = { background = { duration = 100, easing = "linear" },
                                 opacity = { duration = 100, easing = "linear" } } },
              text { content = "abc", foreground = lit:map(function(o) return o and "#ffffff" or "#000000" end),
                     animate = { foreground = { duration = 100, easing = "linear" } } } } } }"##,
        );
        let before = scene.surface("bar@TEST").unwrap().children[0].children[0].rect;
        lua.load(r#"state("lit", false):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();

        let root = scene.surface("bar@TEST").unwrap();
        assert!(root.tick_is_paint_only(), "a colour and an opacity ask the solver nothing");
        let started = root.children[0].children[0].tweens[0].started;
        let instances = [instance_at(&surface, full())];
        assert_eq!(
            scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50)),
            vec!["bar@TEST".to_string()],
            "the tick names the instance it advanced"
        );

        let row = &scene.surface("bar@TEST").unwrap().children[0];
        let (block, label) = (&row.children[0], &row.children[1]);
        assert!((block.opacity - 0.6).abs() < 0.01, "halfway from 0.2 to 1, got {}", block.opacity);
        let Some(PaintStyle::Box { background, .. }) = &block.paint else {
            panic!("a rect paints a box, got {:?}", block.paint)
        };
        let [(node::Fill::Color(background), _)] = background.as_slice() else { panic!("one colour: {background:?}") };
        assert!((background.r - 0.5).abs() < 0.02, "halfway from black to white, got {}", background.r);
        let Some(PaintStyle::Text { content, color, .. }) = &label.paint else {
            panic!("a text paints text, got {:?}", label.paint)
        };
        assert_eq!(&**content, "abc", "the string it was fitted to survives a tick that never measured it");
        assert!((color.r - 0.5).abs() < 0.02, "the label's colour moved too, got {}", color.r);
        assert_eq!(block.rect, before, "nothing a paint-only tick writes can move a rect");
    }

    #[test]
    fn corner_smoothing_dash_shadow_and_blur_tweens_run_on_the_paint_only_tick() {
        // `corner_smoothing` only reshapes the outline, so its tween ticks without the solver and the
        // tick writes the eased value back into the box's radii.
        let (mut scene, lua, shaping, surface) = applied(
            r##"local up = state("up", false)
            return panel { id = "bar", child = rect { width = 10, height = 10, background = "#ffffff", radius = 4,
                corner_smoothing = up:map(function(u) return u and 1 or 0 end),
                border_width = 1, border_color = "#000000", border_dash = { 2 },
                border_dash_offset = up:map(function(u) return u and 8 or 0 end),
                animate = { corner_smoothing = { duration = 100, easing = "linear" },
                            border_dash_offset = { duration = 100, easing = "linear" } } } }"##,
        );
        lua.load(r#"state("up", false):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let root = scene.surface("bar@TEST").unwrap();
        assert!(root.tick_is_paint_only(), "a shape asks the solver nothing");
        let started = root.children[0].tweens[0].started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));
        let Some(PaintStyle::Box { radius, dash, .. }) = &scene.surface("bar@TEST").unwrap().children[0].paint else {
            panic!("a rect paints a box")
        };
        assert!((dash.offset - 4.0).abs() < 0.01, "the dashes march halfway, got {}", dash.offset);
        assert_eq!(radius.0, [4.0; 4]);
        assert!((radius.1 - 0.5).abs() < 0.01, "halfway to 1, got {}", radius.1);

        // ADR-0254, ADR-0256: a shadow and both blurs tween on the paint-only tick, and the tick
        // re-derives the node's `effect` from the values it wrote.
        let (mut scene, lua, shaping, surface) = applied(
            r##"local up = state("up", false)
            return panel { id = "bar", child = rect { width = 10, height = 10, background = "#ffffff",
                shadows = up:map(function(u) return { { blur = u and 8 or 0, offset = { y = u and 4 or 0 } } } end),
                effect = { blur = up:map(function(u) return u and 2 or 0 end),
                           backdrop = { blur = up:map(function(u) return u and 8 or 0 end) } },
                animate = { shadows = { duration = 100, easing = "linear" },
                            effect = { duration = 100, easing = "linear" } } } }"##,
        );
        lua.load(r#"state("up", false):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let root = scene.surface("bar@TEST").unwrap();
        assert!(root.tick_is_paint_only(), "an effect asks the solver nothing");
        let started = root.children[0].tweens[0].started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));
        let effect = &scene.surface("bar@TEST").unwrap().children[0].layout_style.effect;
        let shadow = effect.shadows.first().expect("halfway, the shadow shows");
        assert!((shadow.blur - 4.0).abs() < 0.01 && (shadow.offset.1 - 2.0).abs() < 0.01, "got {shadow:?}");
        assert!((effect.blur - 1.0).abs() < 0.01, "got {}", effect.blur);
        assert!((effect.backdrop - 4.0).abs() < 0.01, "got {}", effect.backdrop);
    }

    /// `width` is not paint-only, so a tree carrying one has to take the relayout path even when
    /// every other tween in it is a colour.
    #[test]
    fn a_tween_the_solver_reads_keeps_the_tree_on_the_relayout_path() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"local wide = state("wide", false)
            return panel { id = "bar", child = row { width = 100, height = 20, spacing = 0, children = {
              rect { height = 10, background = "#ffffff",
                     width = wide:map(function(w) return w and 40 or 10 end),
                     animate = { width = { duration = 100, easing = "linear" } } },
              rect { width = 10, height = 10,
                     background = wide:map(function(w) return w and "#ffffff" or "#000000" end),
                     opacity = wide:map(function(w) return w and 1 or 0.2 end),
                     animate = { background = { duration = 100, easing = "linear" },
                                 opacity = { duration = 100, easing = "linear" } } } } } }"##,
        );
        lua.load(r#"state("wide", false):set(true)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();

        let root = scene.surface("bar@TEST").unwrap();
        assert!(!root.tick_is_paint_only(), "a width is the solver's business");
        let started = root.children[0].children[0].tweens[0].started;
        let instances = [instance_at(&surface, full())];
        scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(50));
        let row = &scene.surface("bar@TEST").unwrap().children[0];
        let (block, beside) = (&row.children[0], &row.children[1]);
        assert!((block.rect.width - 25.0).abs() < 0.5, "halfway from 10 to 40, got {}", block.rect.width);
        // The sibling's tweens are paint-only: they move on the relayout tick, and it is still placed.
        assert!(
            (beside.rect.x - block.rect.x - block.rect.width).abs() < 0.5,
            "placed after the block: {:?}",
            beside.rect
        );
        assert!((beside.opacity - 0.6).abs() < 0.01, "halfway from 0.2 to 1, got {}", beside.opacity);
        let Some(PaintStyle::Box { background, .. }) = &beside.paint else { panic!("a box, got {:?}", beside.paint) };
        let [(node::Fill::Color(background), _)] = background.as_slice() else { panic!("one colour: {background:?}") };
        assert!((background.r - 0.5).abs() < 0.02, "halfway from black to white, got {}", background.r);
    }

    #[test]
    fn a_collapsed_width_stays_collapsed_through_the_pass_after_its_tween() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"local open = state("open", true)
            return panel { id = "bar", child = row { geometry = geometry("g"), children = {
                row { width = open:map(function(o) return o and 34 or 0 end), height = 20,
                    opacity = open:map(function(o) return o and 1 or 0 end),
                    animate = { width = 100, opacity = 100 } },
                text { content = state("other", "a") } } } }"#,
        );
        let width = |scene: &Scene| scene.surface("bar@TEST").unwrap().children[0].children[0].rect.width;
        let pass = |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        pass(&mut scene);
        lua.load(r#"state("open", true):set(false)"#).exec().unwrap();
        pass(&mut scene);
        let started = scene.surface("bar@TEST").unwrap().children[0].children[0].tweens[0].started;
        let instances = [instance_at(&surface, full())];
        for ms in [50, 100, 150] {
            scene.tick(&instances, &shaping, &lua, started + std::time::Duration::from_millis(ms));
        }
        assert_eq!(width(&scene), 0.0, "the tween lands");
        pass(&mut scene);
        assert_eq!(width(&scene), 0.0, "a kept node keeps its landed width");
        lua.load(r#"state("other", "a"):set("b")"#).exec().unwrap();
        pass(&mut scene);
        assert_eq!(width(&scene), 0.0, "and so does a pass another write asked for");
    }

    #[test]
    fn a_lingering_surface_keeps_its_card_tweening_through_the_close() {
        // The root stays visible through `delay` while the card fades and lifts.
        let (mut scene, lua, shaping, surface) = applied(
            r#"local open = state("open", true)
            local linger = computed({ open, delay(open, 147) }, function(now, was) return now or was end)
            return panel { id = "host", visible = linger, child = rect { width = "fill", height = "fill", children = {
                rect { width = "fill", height = "fill" },
                column { width = 100, margin = open:map(function(o) return { left = 30, top = o and 4 or -44 } end),
                    opacity = open:map(function(o) return o and 1 or 0 end),
                    animate = { opacity = { duration = 147, from = 0 }, margin = { duration = 147, easing = "out_quad" } },
                    children = { rect { width = 10, height = 10 } } } } } }"#,
        );
        let card = &scene.surface("host@TEST").unwrap().children[0].children[1];
        assert_eq!(card.tweens.len(), 1, "opacity enters from 0; margin has no from and snaps");
        let entered = card.tweens[0].started;
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, entered + std::time::Duration::from_secs(1));

        lua.load(r#"state("open", true):set(false)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let root = scene.surface("host@TEST").unwrap();
        assert!(root.visible, "delay keeps the surface mapped");
        let card = &root.children[0].children[1];
        assert_eq!(card.tweens.len(), 2, "opacity and margin both leave: {:?}", card.tweens);
        assert!(
            (card.opacity - 1.0).abs() < 0.01 && card.rect.x == 30.0 && card.rect.y == 4.0,
            "the close pass paints from where it was"
        );
        assert!(root.animating());
    }

    fn replay_node(scene: &Scene) -> &ResolvedNode {
        &scene.surface("bar@TEST").unwrap().children[0]
    }

    /// Identical frames play again when `run` changes, even mid-run and after a finished one, and
    /// never while it holds still.
    #[test]
    fn a_changed_run_replays_identical_frames_and_an_unchanged_pass_does_not() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"panel { id = "bar", child = rect { width = 10, height = 10, opacity = 1,
                animate = state("n", 0):map(function(n)
                    return { opacity = { duration = 100, easing = "linear", run = n, keyframes = { 1, 0 } } }
                end) } }"#,
        );
        let instances = [instance_at(&surface, full())];
        let began = replay_node(&scene).tweens[0].started;
        scene.tick(&instances, &shaping, &lua, began + std::time::Duration::from_millis(200));
        assert_eq!(replay_node(&scene).opacity, 0.0, "played out");

        crate::lua::signal::begin_evaluation(&lua);
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        assert_eq!(replay_node(&scene).tweens[0].started, began, "the same run on a pass with the same `run`");

        lua.load(r#"state("n", 0):set(1)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let node = replay_node(&scene);
        assert!(node.tweens.iter().all(|t| t.started > began && !t.resting), "a new run, not the finished one");
        assert!(scene.surface("bar@TEST").unwrap().animating(), "and it asks for frames");
    }

    /// #187: a keyframe run on `effect` whose frames share a `params` table keeps running across
    /// unrelated re-resolves instead of restarting from its first frame.
    #[test]
    fn an_effect_keyframe_run_with_shared_params_does_not_restart_on_unrelated_passes() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r##"local tick = state("tick", 0)
            local run = state("run", 0)
            local SHARED = { k = 1 }
            local function fx(p)
                return { shader = { source = "/s.frag", progress = p, params = SHARED } }
            end
            return panel {
                id = "bar",
                child = rect {
                    width = 200,
                    height = 100,
                    children = tick:map(function(n) return { rect { width = 10 + n, height = 10, background = "#ffffff" } } end),
                    effect = fx(0),
                    animate = run:map(function(r)
                        return { effect = { keyframes = { fx(0), fx(10) }, duration = 10000, easing = "linear", run = r } }
                    end),
                },
            }"##,
        );
        let apply = |scene: &mut Scene, now: Instant| {
            lua.set_app_data(crate::lua::timer::SimClock(now));
            apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        };
        let t0 = Instant::now();
        apply(&mut scene, t0);
        lua.load(r#"state("run", 0):set(1)"#).exec().unwrap();
        let run_start = t0 + Duration::from_secs(1);
        apply(&mut scene, run_start);
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].tweens[0].started, run_start);

        for step in 1..=3u64 {
            lua.load(format!(r#"state("tick", 0):set({step})"#)).exec().unwrap();
            apply(&mut scene, run_start + Duration::from_secs(step));
            let node = &scene.surface("bar@TEST").unwrap().children[0];
            assert_eq!(node.tweens[0].started, run_start, "unrelated tick {step} must not restart the run");
        }

        let instances = [instance_at(&surface, full())];
        scene.tick(&instances, &shaping, &lua, run_start + Duration::from_secs(4));
        let shader = scene.surface("bar@TEST").unwrap().children[0].layout_style.effect.shader.as_ref().unwrap();
        assert!((shader.progress - 4.0).abs() < 0.01, "expected progress 4.0 after 4 s, got {}", shader.progress);
    }

    /// ADR-0261. A `translate` and `scale` loop ticks without a relayout, and the input region
    /// follows it.
    #[test]
    fn a_transform_loop_ticks_paint_only_and_its_input_region_follows() {
        let (mut scene, lua, shaping, surface) = applied(
            r##"panel { id = "bar", child = row { width = 400, height = 40, children = {
                  rect { width = 20, height = 20, background = "#ffffff",
                         animate = { translate = { duration = 100, easing = "linear", loops = "infinite",
                                                   keyframes = { { x = 0, y = 0 }, { x = 200, y = 0 } } },
                                     scale = { duration = 100, easing = "linear", loops = "infinite",
                                               keyframes = { 1, 2 } } } } } } }"##,
        );
        let root = scene.surface("bar@TEST").unwrap();
        assert!(root.tick_is_paint_only(), "a transform asks the solver nothing");
        let (rect, started) = (root.children[0].children[0].rect, root.children[0].children[0].tweens[0].started);
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));

        // Halfway: translate 100, scale 1.5 about the centre, so the box spans x 95..125 and y -5..25, cut at the surface.
        let root = scene.surface("bar@TEST").unwrap();
        let node = &root.children[0].children[0];
        assert_eq!(node.rect, rect, "a paint-only tick moves no rect");
        assert_eq!((node.transform.translate, node.transform.scale), ((100.0, 0.0), (1.5, 1.5)));
        assert_eq!(
            crate::layout::overlay_input_regions(root, (0, 0)),
            [crate::geometry::PhysicalRect { x0: 95, y0: 0, x1: 125, y1: 25 }]
        );
    }

    /// #200: a layout tick keeps the subtrees no tween reaches and re-reads only the box of a node
    /// whose tweens are all geometry, and lands where rebuilding every node and parsing every style
    /// lands: the same rects, published geometry and display list, and a style and paint equal to
    /// a fresh parse of the map.
    #[test]
    fn a_layout_tick_keeps_quiet_subtrees_and_rereads_only_tweened_geometry() {
        use crate::layout::scene::pass::tests::{KEPT_SUBTREES, with_forced_built};
        const SRC: &str = r##"kept = state("kept", "kept")
            local function loop(a, b) return { duration = 200, keyframes = { a, b, a }, loops = "infinite" } end
            return panel { id = "bar", child = column { spacing = 4, children = {
              row { spacing = 2, children = {
                rect { width = 10, height = 10, background = "#ff0000", animate = { width = loop(10, 30) } },
                rect { width = 10, height = 10, background = "#00ff00", geometry = geometry("moved") },
                row { padding = 2, background = "#0000ff", animate = { padding = loop(2, 6) }, children = { rect { width = 4, height = 4 } } },
                rect { width = 8, height = 8, background = "#ffffff", animate = { width = loop(8, 16), background = loop("#000000", "#ffffff") } },
              } },
              row { children = { text { content = "static" }, rect { width = 5, height = 5, margin = 1, animate = { margin = loop(1, 3) } } } },
              row { spacing = 1, min_width = 10, max_width = 60, min_height = 4, max_height = 30,
                animate = { spacing = loop(1, 5), min_width = loop(10, 20), max_width = loop(60, 50), min_height = loop(4, 9), max_height = loop(30, 20) },
                children = { rect { width = 4, height = 4 }, rect { width = 4, height = 4 } } },
              column { children = { text { content = kept }, rect { width = 20, height = 4, background = "#808080" } } },
              text { width = 30, wrap = "word", content = "wrapped words here" },
            } } }"##;
        fn walk(node: &ResolvedNode, out: &mut Vec<(&'static str, LogicalRect)>) {
            out.push((node.kind, node.rect));
            let fresh =
                LayoutStyle { window: node.layout_style.window, ..LayoutStyle::parse(&node.properties).unwrap() };
            assert_eq!(*node.layout_style, fresh, "{}: style", node.kind);
            if !matches!(node.paint, Some(PaintStyle::Text { .. })) {
                assert_eq!(node.paint, node::paint_style(node.kind, &node.properties).unwrap(), "{}: paint", node.kind);
            }
            node.children.iter().for_each(|child| walk(child, out));
        }
        let shaping = ShapingHandle::spawn();
        let [(kept_lua, kept_surface), (built_lua, built_surface)] = [(); 2].map(|()| surface_from(SRC));
        let (mut kept, mut built) = (Scene::new(), Scene::new());
        let start = Instant::now();
        for lua in [&kept_lua, &built_lua] {
            lua.set_app_data(crate::lua::timer::SimClock(start));
        }
        apply_at(&mut kept, std::slice::from_ref(&kept_surface), full(), &shaping, &kept_lua).unwrap();
        with_forced_built(|| apply_at(&mut built, std::slice::from_ref(&built_surface), full(), &shaping, &built_lua))
            .unwrap();
        let geometry = |lua: &mlua::Lua| {
            lua.load(r#"local g = geometry("moved"):get() return g.x, g.width"#).eval::<(f32, f32)>().unwrap()
        };
        KEPT_SUBTREES.set(0);
        GEOMETRY_REREADS.set(0);
        for ms in [30, 70, 100, 130, 190] {
            let now = start + std::time::Duration::from_millis(ms);
            assert!(!kept.tick(&[instance_at(&kept_surface, full())], &shaping, &kept_lua, now).is_empty());
            with_forced_built(|| built.tick(&[instance_at(&built_surface, full())], &shaping, &built_lua, now));
            let (k, b) = (kept.surface("bar@TEST").unwrap(), built.surface("bar@TEST").unwrap());
            let (mut kr, mut br) = (Vec::new(), Vec::new());
            walk(k, &mut kr);
            walk(b, &mut br);
            assert_eq!(kr, br, "{ms} ms: rects");
            assert_eq!(geometry(&kept_lua), geometry(&built_lua), "{ms} ms: published geometry");
            assert_eq!(crate::layout::paint::build(k, 1.0, None), crate::layout::paint::build(b, 1.0, None), "{ms} ms");
        }
        assert!(geometry(&kept_lua).0 > 12.0, "the kept sibling moved with the tween");
        // Both scenes took the geometry path, not a full parse, on every geometry-only node of every
        // tick: the width, padding, margin and min/max/spacing ones.
        assert_eq!(GEOMETRY_REREADS.take(), 2 * 5 * 4, "geometry rereads");
        // Each tick keeps the moved rect, the padded and the min/max rows' children, the static text
        // and the whole kept column; the wrapped text, which refits, is rebuilt.
        assert_eq!(KEPT_SUBTREES.replace(0), 5 * 6, "kept per tick");
        // The pass after the ticks keeps what their memos still vouch for and rebuilds the one written.
        for lua in [&kept_lua, &built_lua] {
            lua.load(r#"kept:set("written")"#).exec().unwrap();
        }
        apply_at(&mut kept, std::slice::from_ref(&kept_surface), full(), &shaping, &kept_lua).unwrap();
        assert!(KEPT_SUBTREES.get() > 0, "the pass kept the subtrees the ticks carried");
        with_forced_built(|| apply_at(&mut built, std::slice::from_ref(&built_surface), full(), &shaping, &built_lua))
            .unwrap();
        let (mut kr, mut br) = (Vec::new(), Vec::new());
        walk(kept.surface("bar@TEST").unwrap(), &mut kr);
        walk(built.surface("bar@TEST").unwrap(), &mut br);
        assert_eq!(kr, br, "the pass after the ticks");
        let written = &kept.surface("bar@TEST").unwrap().children[0].children[3].children[0];
        assert!(
            matches!(&written.paint, Some(PaintStyle::Text { content, .. }) if &**content == "written"),
            "{written:?}"
        );
    }

    /// ADR-0426: a layout tween inside a box of fixed pixel size relays out that box alone, and
    /// every tick, and the pass after them, comes out as the full relayout's: boxes off whole
    /// pixels, a child overflowing its box, a box inside a box, a tween that ends, a paint-only
    /// sibling and a geometry reader on a tweening node. A stretched pixel box is no box, though a
    /// box inside it is; under a scroll the tick takes the full path.
    #[test]
    fn a_layout_tween_in_a_fixed_box_relays_out_that_box_alone_as_the_full_relayout_would() {
        use crate::layout::scene::pass::tests::with_forced_built;
        const SRC: &str = r##"written = state("written", "before")
            local function loop(a, b) return { duration = 200, keyframes = { a, b, a }, loops = "infinite" } end
            local function card(child) return rect { width = 50, height = 40, background = "#202020", children = { child } } end
            return panel { id = "bar", child = column { padding = 1.5, spacing = 2.25, children = {
              row { wrap = true, spacing = 3, children = {
                card(rect { height = 10, background = "#ff0000", animate = { width = loop(10, 30) },
                  children = { rect { width = 4, height = 4 } } }),
                card(rect { width = 20, height = 10, background = "#000000", animate = { background = loop("#000000", "#ffffff") } }),
                card(rect { height = 10, background = "#00ff00", geometry = geometry("inner"), animate = { width = loop(40, 70) } }),
                card(rect { width = 30, height = 30, children = { rect { height = 5, animate = { width = loop(5, 25) } } } }),
                card(rect { width = 10, height = 10, animate = { width = { duration = 100, keyframes = { 10, 20 } } } }),
                card(text { content = written }),
              } },
            } } }"##;
        const STRETCHED: &str = r##"local tween = { duration = 200, keyframes = { 5, 25, 5 }, loops = "infinite" }
            return panel { id = "bar", child = row { height = 100, children = {
              row { width = 50, height = 40, align_v = "stretch", children = {
                rect { width = 10, height = 100 },
                rect { width = 10, height = "50%" },
                rect { width = 20, height = 20, children = { rect { height = 5, animate = { width = tween } } } },
              } },
            } } }"##;
        const SCROLLED: &str = r##"return panel { id = "bar", child = row { width = 60, scroll = scroll("s"), children = {
              rect { width = 50, height = 40, children = { rect { height = 10, animate = { width = { duration = 200, keyframes = { 10, 30, 10 }, loops = "infinite" } } } } },
            } } }"##;
        // A box that moves, and one a list places, take the full relayout.
        const MOVED: &str = r##"return panel { id = "bar", child = row { children = {
              rect { width = 50, height = 40, animate = { move = 100 }, children = { rect { height = 10, animate = { width = { duration = 200, keyframes = { 10, 30, 10 }, loops = "infinite" } } } } },
            } } }"##;
        const LISTED: &str = r##"return panel { id = "bar", child = list { items = { 1 }, each = function()
              return rect { width = 50, height = 40, children = { rect { height = 10, animate = { width = { duration = 200, keyframes = { 10, 30, 10 }, loops = "infinite" } } } } }
            end } }"##;
        fn walk(node: &ResolvedNode, out: &mut Vec<(&'static str, LogicalRect)>) {
            out.push((node.kind, node.rect));
            let fresh =
                LayoutStyle { window: node.layout_style.window, ..LayoutStyle::parse(&node.properties).unwrap() };
            assert_eq!(*node.layout_style, fresh, "{}: style", node.kind);
            node.children.iter().for_each(|child| walk(child, out));
        }
        let rects = |scene: &Scene| {
            let mut out = Vec::new();
            walk(scene.surface("bar@TEST").unwrap(), &mut out);
            out
        };
        let shaping = ShapingHandle::spawn();
        for (src, boxes, after) in [(SRC, 4, 3), (STRETCHED, 1, 1), (SCROLLED, 0, 0), (MOVED, 0, 0), (LISTED, 0, 0)] {
            let [(scoped_lua, scoped_surface), (built_lua, built_surface)] = [(); 2].map(|()| surface_from(src));
            let (mut scoped, mut built) = (Scene::new(), Scene::new());
            let start = Instant::now();
            for lua in [&scoped_lua, &built_lua] {
                lua.set_app_data(crate::lua::timer::SimClock(start));
            }
            apply_at(&mut scoped, std::slice::from_ref(&scoped_surface), full(), &shaping, &scoped_lua).unwrap();
            with_forced_built(|| {
                apply_at(&mut built, std::slice::from_ref(&built_surface), full(), &shaping, &built_lua)
            })
            .unwrap();
            for ms in [30, 70, 100, 130, 190] {
                BOXES_SOLVED.set(0);
                let now = start + std::time::Duration::from_millis(ms);
                assert!(!scoped.tick(&[instance_at(&scoped_surface, full())], &shaping, &scoped_lua, now).is_empty());
                assert_eq!(BOXES_SOLVED.take(), if ms > 100 { after } else { boxes }, "{ms} ms: boxes solved alone");
                with_forced_built(|| built.tick(&[instance_at(&built_surface, full())], &shaping, &built_lua, now));
                assert_eq!(rects(&scoped), rects(&built), "{ms} ms: rects");
                let (s, b) = (scoped.surface("bar@TEST").unwrap(), built.surface("bar@TEST").unwrap());
                assert_eq!(
                    crate::layout::paint::build(s, 1.0, None),
                    crate::layout::paint::build(b, 1.0, None),
                    "{ms} ms"
                );
                if src == SRC {
                    let inner = |lua: &mlua::Lua| {
                        lua.load(r#"local g = geometry("inner"):get() return g.x, g.y, g.width"#)
                            .eval::<(f32, f32, f32)>()
                            .unwrap()
                    };
                    assert_eq!(inner(&scoped_lua), inner(&built_lua), "{ms} ms: published geometry");
                }
            }
            if src == SRC {
                // The pass after the ticks places the boxes again from the surface's solve.
                for lua in [&scoped_lua, &built_lua] {
                    lua.load(r#"written:set("after")"#).exec().unwrap();
                }
            }
            apply_at(&mut scoped, std::slice::from_ref(&scoped_surface), full(), &shaping, &scoped_lua).unwrap();
            with_forced_built(|| {
                apply_at(&mut built, std::slice::from_ref(&built_surface), full(), &shaping, &built_lua)
            })
            .unwrap();
            assert_eq!(rects(&scoped), rects(&built), "the pass after the ticks");
        }
    }

    /// What one tick costs on `read_seam_cost`'s 162-node tree, one node tweening, and on #200's
    /// 16 x 24 grid of width keyframes, every row or only the first animated:
    /// `MANTLE_PROFILE=1 cargo test -p renderer --release tick_cost -- --ignored --nocapture`.
    /// Ignored for the same reasons; the profile variable adds the relayout's split. `state` is the
    /// protocol state a ticked surface re-derives: 1.5us against a 2.6us paint-only tick, which is
    /// why a tick that cannot move a region still re-derives it rather than tracking which can.
    #[test]
    #[ignore]
    fn tick_cost() {
        let shaping = ShapingHandle::spawn();
        for (tweened, from, to) in [("width", "8", "40"), ("background", r##""#000000""##, r##""#ffffff""##)] {
            let (lua, surface) = surface_from(&format!(
                r##"local v = state("v", {from})
                local kids = {{}}
                for i = 1, 40 do
                  kids[i] = row {{ spacing = 2, background = "#204080FF", children = {{
                    rect {{ width = 8, height = 8, background = "#FFFFFFFF" }},
                    text {{ content = "item " .. i, font_size = 12 }},
                    rect {{ width = 8, height = 8, background = "#00FF00FF" }} }} }}
                end
                kids[1] = rect {{ width = 8, height = 8, background = "#FFFFFFFF", {tweened} = v,
                  animate = {{ {tweened} = {{ duration = 60000, easing = "linear" }} }} }}
                return panel {{ id = "bar", layer = "top", child = row {{ spacing = 4, children = kids }} }}"##
            ));
            let mut scene = Scene::new();
            apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            lua.load(format!(r#"state("v", {from}):set({to})"#)).exec().unwrap();
            apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            let started = scene.surface("bar@TEST").unwrap().children[0].children[0].tweens[0].started;
            let instances = [instance_at(&surface, full())];
            let ticks = 2_000u32;
            scene.take_tick_split();
            let clock = Instant::now();
            for frame in 0..ticks {
                let now = started + std::time::Duration::from_micros(u64::from(frame) * 100);
                assert!(!scene.tick(&instances, &shaping, &lua, now).is_empty());
            }
            let per = |d: Duration| d.as_secs_f64() * 1e6 / f64::from(ticks);
            let (elapsed, split) = (clock.elapsed(), scene.take_tick_split());
            // What `App::apply_resolved_state` derives from the tree a tick left.
            let tree = scene.surface("bar@TEST").unwrap();
            let clock = Instant::now();
            for _ in 0..ticks {
                std::hint::black_box((
                    node::panel_spec(&tree.properties).unwrap(),
                    crate::layout::overlay_input_regions(tree, (0, 0)),
                    crate::layout::blur_regions(tree, (0, 0)),
                ));
            }
            println!(
                "TICK tweened={tweened} per_tick={:.1}us (clone={:.1} prepare={:.1} solve={:.1}) state={:.1}us",
                per(elapsed),
                per(split.clone),
                per(split.prepare),
                per(split.solve),
                per(clock.elapsed()),
            );
        }
        // #200: a 16 x 24 grid of looping width keyframes, every row animated or only the first.
        for dense in [true, false] {
            let (lua, surface) = surface_from(&format!(
                r##"local rows = {{}}
                for j = 1, 16 do
                  local tiles = {{}}
                  for i = 1, 24 do
                    tiles[i] = rect {{ width = 24, height = 20, background = "#a6c8e2",
                      animate = ({dense} or j == 1) and {{ width = {{ duration = 250, keyframes = {{ 24, 33, 24 }}, loops = "infinite" }} }} or nil }}
                  end
                  rows[j] = row {{ spacing = 4, children = tiles }}
                end
                return panel {{ id = "bar", layer = "top", child = column {{ width = 900, spacing = 8, children = rows }} }}"##
            ));
            let mut scene = Scene::new();
            apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
            let instances = [instance_at(&surface, full())];
            let (ticks, start) = (2_000u32, Instant::now());
            scene.take_tick_split();
            let clock = Instant::now();
            for frame in 0..ticks {
                let now = start + std::time::Duration::from_micros(u64::from(frame) * 500);
                assert!(!scene.tick(&instances, &shaping, &lua, now).is_empty());
            }
            let per = |d: Duration| d.as_secs_f64() * 1e6 / f64::from(ticks);
            let (elapsed, split) = (clock.elapsed(), scene.take_tick_split());
            println!(
                "TICK grid dense={dense} per_tick={:.1}us (clone={:.1} prepare={:.1} solve={:.1})",
                per(elapsed),
                per(split.clone),
                per(split.prepare),
                per(split.solve),
            );
        }
    }

    /// Two instances of one surface, one per output, as `output = "all"` makes them.
    fn two_outputs(surface: &VirtualNode) -> [SurfaceInstance; 2] {
        ["A", "B"].map(|output| SurfaceInstance {
            instance_id: format!("bar@{output}"),
            output: output.to_string(),
            ..instance_at(surface, full())
        })
    }

    /// `tick_cost`'s tree on two outputs, one at 165 Hz and one at 60 Hz, for one second: ticking
    /// every animating instance on each callback, against ticking only the one whose callback it
    /// was. `cargo test -p renderer --release mixed_refresh_tick_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn mixed_refresh_tick_cost() {
        let (lua, surface) = surface_from(
            r##"local v = state("v", 8)
            local kids = {}
            for i = 1, 40 do
              kids[i] = row { spacing = 2, background = "#204080FF", children = {
                rect { width = 8, height = 8, background = "#FFFFFFFF" },
                text { content = "item " .. i, font_size = 12 },
                rect { width = 8, height = 8, background = "#00FF00FF" } } }
            end
            kids[1] = rect { width = v, height = 8, animate = { width = { duration = 60000, easing = "linear" } } }
            return panel { id = "bar", child = row { spacing = 4, children = kids } }"##,
        );
        let shaping = ShapingHandle::spawn();
        let [a, b] = two_outputs(&surface);
        let mut callbacks: Vec<(u64, &SurfaceInstance)> = (0..165u64).map(|i| (i * 1_000_000 / 165, &a)).collect();
        callbacks.extend((0..60u64).map(|i| (i * 1_000_000 / 60, &b)));
        callbacks.sort_by_key(|(at, _)| *at);
        for per_surface in [false, true] {
            let mut scene = Scene::new();
            let both = [a.clone(), b.clone()];
            scene.apply(std::slice::from_ref(&surface), &both, &shaping, &lua).unwrap();
            lua.load(r#"state("v", 8):set(40)"#).exec().unwrap();
            scene.apply(std::slice::from_ref(&surface), &both, &shaping, &lua).unwrap();
            lua.load(r#"state("v", 8):set(8)"#).exec().unwrap();
            let started = scene.surface("bar@A").unwrap().children[0].children[0].tweens[0].started;
            let (clock, mut relaid) = (Instant::now(), 0);
            for (at, due) in &callbacks {
                let now = started + std::time::Duration::from_micros(*at);
                let ticked = if per_surface {
                    scene.tick([*due], &shaping, &lua, now)
                } else {
                    scene.tick(&both, &shaping, &lua, now)
                };
                relaid += ticked.len();
            }
            println!(
                "MIXED per_surface={per_surface} relayouts={relaid} total={:.1}ms",
                clock.elapsed().as_secs_f64() * 1e3
            );
        }
    }

    #[test]
    fn font_size_tween_invalidates_text_memo() {
        let (mut scene, lua, shaping, surface) = applied(
            r#"return panel { id = "bar", child = text { content = "Hello World",
                font_size = state("fs", 12),
                animate = { font_size = { duration = 100, easing = "linear" } } } }"#,
        );
        let width_12 = scene.surface("bar@TEST").unwrap().children[0].rect.width;

        lua.load(r#"state("fs", 12):set(36)"#).exec().unwrap();
        apply_at(&mut scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let started = scene.surface("bar@TEST").unwrap().children[0].tweens[0].started;

        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(50));
        let width_mid = scene.surface("bar@TEST").unwrap().children[0].rect.width;
        assert!(width_mid > width_12, "box must grow as font_size tweens: {width_12} vs {width_mid}");

        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(150));
        let width_36 = scene.surface("bar@TEST").unwrap().children[0].rect.width;
        assert!(width_36 > width_mid, "completed tween must reach full size: {width_mid} vs {width_36}");

        // Tick after completion: memo is locked in and text retains the final shaped width.
        scene.tick(&[instance_at(&surface, full())], &shaping, &lua, started + std::time::Duration::from_millis(200));
        assert_eq!(scene.surface("bar@TEST").unwrap().children[0].rect.width, width_36);
    }

    /// Ticks leave a typed tween's map entry behind. The pass after them reads what the tick
    /// displayed, a dropped tween's strip writes it back, and a settled tween leaves the target.
    #[test]
    fn a_pass_and_a_strip_after_typed_ticks_see_what_the_tick_displayed() {
        let mut scene = Scene::new();
        let shaping = ShapingHandle::spawn();
        let (lua, surface) = surface_from(
            r#"return panel { id = "bar", child = rect { width = 10, height = 10, opacity = state("o", 0.2),
                animate = { opacity = { duration = 100, easing = "linear" } } } }"#,
        );
        let apply =
            |scene: &mut Scene| apply_at(scene, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        let rect = |scene: &Scene| scene.surface("bar@TEST").unwrap().children[0].clone();
        apply(&mut scene);
        lua.load(r#"state("o", 0.2):set(1)"#).exec().unwrap();
        apply(&mut scene);
        let started = rect(&scene).tweens[0].started;
        let instances = [instance_at(&surface, full())];
        scene.tick(&instances, &shaping, &lua, started + Duration::from_millis(50));

        let node = rect(&scene);
        assert!((node.opacity - 0.6).abs() < 1e-6, "halfway, got {}", node.opacity);
        assert_eq!(node.tweens[0].shown, Some(node::Animatable::Number(node.opacity)), "the tick's sample");
        assert_ne!(node.properties.get("opacity"), None, "the map holds an older value");
        let behind = node::Animatable::from_value("opacity", node.properties.get("opacity")).unwrap();
        assert_ne!(behind, Some(node::Animatable::Number(node.opacity)), "and it is not the displayed one");

        // Not back to 0.2, which would be a reversal timed by the pass's own clock.
        lua.load(r#"state("o", 0.2):set(0.5)"#).exec().unwrap();
        apply(&mut scene);
        let again = rect(&scene);
        assert_eq!(again.tweens[0].from, node::Animatable::Number(node.opacity), "a pass starts from the tick's value");
        assert_eq!(again.tweens[0].shown, None, "a pass writes the map itself");

        scene.tick(&instances, &shaping, &lua, again.tweens[0].started + Duration::from_millis(20));
        let mut stripped = rect(&scene);
        let shown = stripped.tweens[0].shown.clone();
        strip_tweens(&mut stripped, &lua);
        let held = node::Animatable::from_value("opacity", stripped.properties.get("opacity")).unwrap();
        assert!(
            stripped.tweens.is_empty() && held == shown,
            "a strip writes the sample back before it drops the tween"
        );
        scene.tick(&instances, &shaping, &lua, again.tweens[0].started + Duration::from_millis(200));
        assert_eq!(rect(&scene).opacity, 0.5, "a settled tween shows its target");
        let settled = rect(&scene);
        assert_eq!(
            node::Animatable::from_value("opacity", settled.properties.get("opacity")).unwrap(),
            Some(node::Animatable::Number(0.5))
        );
    }

    /// A typed tween leaves the map behind and writes its sample into the style. It has to land
    /// where the map route's parse does, at the start, mid-flight and at the end, for every kind
    /// the typed route covers, eased, sequenced or sprung; a retarget mid-flight has to start from
    /// the same value either way; and a `sync` has to bring the map to what the map route holds.
    #[test]
    fn a_typed_tween_lands_in_the_style_as_the_map_route_parses_it_and_retargets_from_it() {
        let lua = mlua::Lua::new();
        let now = Instant::now();
        let ms = Duration::from_millis;
        let eased = |from: &str| format!(r#"{{ duration = 100, easing = "linear", from = {from} }}"#);
        let sprung = |from: &str| format!("{{ spring = {{ stiffness = 200, damping = 8 }}, from = {from} }}");
        let shadows = r##"{ { color = "#336699cc", blur = 12, offset = { x = 1.5, y = 2.5 } }, { color = "#12345680", blur = 3 } }"##;
        let shadow_from = r##"{ { color = "#33669900", blur = 0 } }"##;
        // The property, its target, how it animates and the target a retarget moves to.
        let cases = [
            ("opacity", "1", eased("0.2"), "0.5"),
            ("rotate", "90", eased("0"), "-30"),
            ("scale", "2", eased("1"), "0.5"),
            ("scale", "{ x = 2, y = 0.5 }", eased("{ x = 1 }"), "{ y = 3 }"),
            ("translate", "{ x = 20, y = -8 }", eased("{ x = 0 }"), "{ x = 3, y = 3 }"),
            ("origin", "{ x = 0, y = 1 }", eased("{ x = 0.5, y = 0.5 }"), "{ x = 1 }"),
            ("shadows", shadows, eased(shadow_from), r##"{ { color = "#ff0000", blur = 6 } }"##),
            ("effect", "{ blur = 6, saturate = 1.5, backdrop = { blur = 3 } }", eased("{ blur = 0 }"), "{ blur = 2 }"),
            (
                "effect",
                r#"{ blur = 6, backdrop = { blur = 3, mask = { source = "/tmp/m.svg" } } }"#,
                eased("{ blur = 0 }"),
                "{ blur = 2 }",
            ),
            (
                "effect",
                "{ blur = 2, shader = { source = \"/tmp/x.frag\", progress = 1 } }",
                eased("{ blur = 0 }"),
                "{ blur = 3 }",
            ),
            (
                "effect",
                "{ blur = 2, shader = { source = \"/tmp/x.frag\", input = \"backdrop\", progress = 1 } }",
                eased("{ blur = 0 }"),
                "{ blur = 3 }",
            ),
            ("opacity", "1", "{ duration = 100, keyframes = { 0.2, 1, 0.5 } }".into(), "0.5"),
            (
                "translate",
                "{ x = 1 }",
                "{ duration = 100, keyframes = { { x = 0 }, { x = 10, y = 4 }, { x = -5 } } }".into(),
                "{ x = 3 }",
            ),
            (
                "effect",
                "{ blur = 6 }",
                "{ duration = 100, keyframes = { { blur = 0 }, { blur = 6 } } }".into(),
                "{ blur = 2 }",
            ),
            ("opacity", "1", sprung("0.2"), "0.5"),
            ("scale", "{ x = 2, y = 0.5 }", sprung("{ x = 1 }"), "{ y = 3 }"),
        ];
        let parsed = |map: &node::PropMap| {
            let style = LayoutStyle::parse(map).unwrap();
            (style.opacity, style.transform, style.effect)
        };
        for (property, to, entry, next) in &cases {
            let source = |to: &str| format!("return {{ {property} = {to}, animate = {{ {property} = {entry} }} }}");
            let mut props = node::rect_props(&lua, &source(to));
            let tweens = node::retarget("rect", None, &mut props, now, &lua, false).unwrap().0;
            assert_eq!(tweens.len(), 1, "{property} starts a tween");
            let next_props = node::rect_props(&lua, &source(next));
            for at in [0, 37, 100, 5000] {
                let when = now + ms(at);
                let [old, typed] = [false, true].map(|typed| {
                    let (mut tweens, mut map) = (tweens.clone(), std::rc::Rc::new(props.clone()));
                    let samples = node::step(&mut tweens, &mut map, when, &lua, typed).unwrap();
                    let mut style = LayoutStyle::parse(&props).unwrap();
                    overlaid(&mut style, &samples).unwrap();
                    node::commit(&mut tweens, &mut map, samples, when, &lua).unwrap();
                    (tweens, map, (style.opacity, style.transform, style.effect))
                });
                let expected = parsed(&old.1);
                assert_eq!(typed.2, expected, "{property} at {at}ms");
                assert_eq!(old.0.len(), typed.0.len(), "{property} at {at}ms: the same tweens arrive");
                let mut synced = typed.0.clone();
                let mut map = (*typed.1).clone();
                node::sync(&mut synced, &mut map, &lua).unwrap();
                assert_eq!(parsed(&map), expected, "{property} at {at}ms: a sync catches the map up");
                if typed.0.iter().any(|tween| tween.shown.is_some()) {
                    assert_eq!(
                        typed.1.get(property),
                        props.get(property),
                        "{property} at {at}ms: the map stays behind"
                    );
                }
                if at == 37 {
                    // Compared as text: an effect's carried shader is a table each route holds its own copy of.
                    let retarget = |tweens: &[node::Tween], map: &node::PropMap| {
                        let mut props = next_props.clone();
                        let tweens = node::retarget("rect", Some((tweens, map)), &mut props, when + ms(3), &lua, false)
                            .unwrap()
                            .0;
                        let mut text = format!("{tweens:?}");
                        while let Some(at) = text.find("Ref(0x") {
                            let end = at + text[at..].find(')').unwrap();
                            text.replace_range(at..=end, "Ref");
                        }
                        text
                    };
                    assert_eq!(
                        retarget(&typed.0, &typed.1),
                        retarget(&old.0, &old.1),
                        "{property}: a retarget starts from the same value"
                    );
                }
            }
        }
        let mut named: Vec<_> = cases.iter().map(|case| case.0).collect();
        named.sort_unstable();
        named.dedup();
        let mut typed = node::TYPED.to_vec();
        typed.sort_unstable();
        assert_eq!(named, typed, "every typed property is covered here, and this covers no other");
        let mut style = LayoutStyle::parse(&node::rect_props(&lua, "return {}")).unwrap();
        for sample in [("background", node::Animatable::Number(1.0)), ("translate", node::Animatable::Number(1.0))] {
            assert!(overlaid(&mut style, &[sample]).is_err(), "a sample the style cannot take is refused");
        }
    }

    #[test]
    fn a_delayed_move_holds_until_its_deadline_then_animates_and_settles() {
        let ms = Duration::from_millis;
        let (mut scene, lua, shaping, surface) = applied(
            r#"local a = rect { id = "a", width = 10, height = 10 }
               local b = rect { id = "b", width = 10, height = 10, visible = state("shown", true),
                   animate = { move = { duration = 100, delay = 50, easing = "linear" } } }
               return panel { id = "bar", child = row { width = 100, children = state("kids", { a, b }) } }"#,
        );
        let instances = [instance_at(&surface, full())];
        let moved = |s: &Scene| s.surface("bar@TEST").unwrap().children[0].children[0].movement.clone();
        let step = |s: &mut Scene, cmd: &str| {
            lua.load(cmd).exec().unwrap();
            apply_at(s, std::slice::from_ref(&surface), full(), &shaping, &lua).unwrap();
        };
        step(&mut scene, "local k=state('kids',{}):get(); state('kids',{}):set({k[2],k[1]})");
        let started = moved(&scene).unwrap().started;
        let (root, mut hold, mut h2) = (scene.surface("bar@TEST").unwrap(), None, None);
        assert!(
            root.animating() && !root.needs_frames(started + ms(49), &mut hold, None) && hold == Some(started + ms(50))
        );
        assert!(root.needs_frames(started + ms(50), &mut h2, None) && h2.is_none());
        assert_eq!(scene.tick(&instances, &shaping, &lua, started + ms(50)), ["bar@TEST"]);
        assert_eq!(moved(&scene).unwrap().offset.0, 10.0);
        assert!(scene.surface("bar@TEST").unwrap().needs_frames(started + ms(50), &mut None, None));
        scene.tick(&instances, &shaping, &lua, started + ms(100));
        assert_eq!(moved(&scene).unwrap().offset.0, 5.0);
        scene.tick(&instances, &shaping, &lua, started + ms(150));
        let root = scene.surface("bar@TEST").unwrap();
        assert!(moved(&scene).is_none() && !root.animating() && !root.needs_frames(started + ms(150), &mut None, None));
        step(&mut scene, "local k=state('kids',{}):get(); state('kids',{}):set({k[2],k[1]})");
        step(&mut scene, "state('shown',true):set(false)");
        let (root, mut hold) = (scene.surface("bar@TEST").unwrap(), None);
        assert!(!root.animating() && !root.needs_frames(Instant::now(), &mut hold, None) && hold.is_none());
    }
}
