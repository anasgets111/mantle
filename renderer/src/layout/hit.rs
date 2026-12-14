//! Pointer hit-testing: the chain of nodes under one point (ADR-0050 decision 1).
//!
//! Pure: unlike the rest of the pointer path, this only decides what a click means. Other
//! pointer-path work owns live `wl_pointer` and `wl_surface` objects.

use crate::layout::field_rows;
use crate::layout::node::Typeface;
use crate::layout::node::{
    Affine, ClipShape, IDENTITY_AFFINE, PaintStyle, TextAlign, apply_affine, compose_affine, fields, font_runs,
    invert_affine,
};
use crate::layout::scene::ResolvedNode;
use crate::text::atlas::x_spans;
use crate::text::shaping::{self, ShapeResult, ShapedLine, ShapingHandle};
use crate::text::snap::LogicalRect;
use cursor_icon::CursorIcon;

/// A point in one surface's logical coordinates -- the space `wl_pointer`'s `position` already
/// arrives in, and the space [`hit_path`] accumulates each node's parent-relative rect into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalPoint {
    pub x: f32,
    pub y: f32,
}

impl LogicalPoint {
    /// A `wl_pointer` position, which arrives as `f64`.
    pub fn from_position((x, y): (f64, f64)) -> Self {
        Self { x: x as f32, y: y as f32 }
    }
}

/// Every node containing `point`, root-first and deepest-last; empty if the point misses `root`.
///
/// A path, not a topmost node: the supported tree is a clickable node whose `text` child has no
/// `on_click`; returning only the deepest node would mean no container's handler ever fires
/// (ADR-0050 decision 1). Callers scan from the deep end for the handler or kind they want.
///
/// Three rules, all load-bearing:
///
/// - **Containment gates descent.** A node whose rect does not hold the point is not entered and
///   neither are its children, unless it does not clip (ADR-0328). This makes the hittable region of an overflowing child exactly its
///   intersection with every ancestor -- the same region `paint::canvas::run`'s `intersect_scissor`
///   chain draws it in, so hitting and painting agree on overflow without either walk carrying a
///   clip rect.
/// - **Children in reverse.** `run` paints in [`ResolvedNode::painted_children`] order, so the
///   last is on top and is asked first; the first child that yields a hit wins.
/// - **Half-open bounds**, `rect.x <= point.x < rect.x + rect.width`. Two nodes sharing an edge
///   must not both claim it, and a zero-area rect must contain nothing.
///
/// `ResolvedNode::rect` is parent-relative. [`absolute_rect`] recovers a hit node's absolute rect
/// from the path, which is why the return value is the whole chain.
///
/// `layout::scene::MAX_TREE_DEPTH` refuses a tree deeper than 64 levels at resolve time.
pub fn hit_path(root: &ResolvedNode, point: LogicalPoint) -> Vec<&ResolvedNode> {
    let mut path = Vec::new();
    descend(root, point, 0.0, 0.0, true, &mut path);
    path
}

/// The `href` of the styled run under `point` in a `text` node, or `None` when the point is on
/// plain text, past the end of a line, or below the last one (ADR-0106). `point` is in the node's
/// own coordinates.
///
/// The geometry is paint's own: the rows [`ShapingHandle::shape_lines`] lays out, a `line_height`
/// apart, under the same alignment (ADR-0211); a link's spans are the ones its underline draws, so a
/// link on half a ligature takes that half.
pub fn link_under(node: &ResolvedNode, point: LogicalPoint, shaping: &ShapingHandle) -> Option<String> {
    let Some(PaintStyle::Text { content, runs, face, align, .. }) = node.paint.as_ref() else {
        return None;
    };
    // Paint lays the rows out inside `padding`.
    let inner = node.content_box(LogicalRect { x: 0.0, y: 0.0, ..node.rect });
    let point = LogicalPoint { x: point.x - inner.x, y: point.y - inner.y };
    if runs.iter().all(|run| run.href.is_none()) || point.y < 0.0 {
        return None;
    }
    let mut row = (point.y / face.line_height) as usize;
    for (line_start, shaped) in
        shaping.shape_lines(content, &font_runs(runs), face.shaping_style(), face.font.as_ref(), None)
    {
        let Some(laid) = shaped.shaped.get(row) else {
            row -= shaped.shaped.len();
            continue;
        };
        let left = align.line_left(laid.rtl, 0.0, inner.width, laid.width);
        let x = point.x - left;
        let on = |range: &std::ops::Range<usize>| {
            let range = range.start.saturating_sub(line_start)..range.end.saturating_sub(line_start);
            x_spans(content.get(line_start..).unwrap_or_default(), &laid.glyphs, range)
                .iter()
                .any(|(x0, x1)| (*x0..*x1).contains(&x))
        };
        return runs.iter().filter(|run| run.href.is_some() && on(&run.range)).find_map(|run| run.href.clone());
    }
    None
}

/// Byte offset in `text` nearest a press at `point` in the innermost plain `textfield` on `path`,
/// or `None` when there is none or it draws nothing (ADR-0236). `point` is surface-local, as
/// [`hit_path`] takes it.
///
/// Measured where paint puts the same string (ADR-0211): one shaped line under the field's own
/// alignment, and the first cluster whose midpoint the press has not passed.
/// A `multiline` field answers from its row under the press.
pub fn caret_at(
    path: &[&ResolvedNode],
    point: LogicalPoint,
    text: &str,
    caret: usize,
    shaping: &ShapingHandle,
) -> Option<(usize, bool)> {
    let depth = path.iter().rposition(|node| node.kind == "textfield")?;
    // A masked field has none: a position inside a secret is one nothing outside `SecureBuffer`
    // may hold (ADR-0064).
    let Some(PaintStyle::TextField { target: None, face, align, caret: bar, multiline, .. }) =
        path[depth].paint.as_ref()
    else {
        return None;
    };
    let rect = path[depth].content_box(absolute_rect(&path[..=depth])?);
    let (x, y) = apply_affine(invert_affine(path_transform(&path[..=depth]))?, point.x, point.y);
    if multiline.is_some() {
        let width = field_rows::wrap_width(rect.width, bar.width);
        return field_rows::with_rows(text, face, width, shaping, |rows| {
            let scroll = field_rows::clamp_scroll(path[depth].scrolled, rows.len(), face.line_height, rect.height);
            let row = rows.get(((y - rect.y + scroll) / face.line_height).max(0.0) as usize).or(rows.last())?;
            Some(row.caret_at(x - row.left(*align, rect.x, width)))
        });
    }
    let shaped = field_line(text, face, shaping)?;
    let laid = shaped.shaped.first()?;
    // The same slide paint applies, or a scrolled draft answers every press with the wrong byte.
    let left = field_line_left(text, Some(laid), *align, rect.x, rect.x + rect.width, caret, bar.width, 1.0);
    Some((shaping::caret_at(text, laid, x - left, text.len()), false))
}

pub(crate) fn field_line(text: &str, face: &Typeface, shaping: &ShapingHandle) -> Option<ShapeResult> {
    shaping
        .shape_lines(text, &[], face.shaping_style(), face.font.as_ref(), None)
        .into_iter()
        .next()
        .map(|(_, shaped)| shaped)
}

/// `x0`/`x1` are in the output's units, the line and `thickness` logical, `scale` taking them there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn field_line_left(
    text: &str,
    line: Option<&ShapedLine>,
    align: TextAlign,
    x0: f32,
    x1: f32,
    caret: usize,
    thickness: f32,
    scale: f32,
) -> f32 {
    let left = align.line_left(line.is_some_and(|line| line.rtl), x0, x1, line.map_or(0.0, |line| line.width * scale));
    shaping::caret_visible_left(
        left,
        x0,
        x1,
        line.map_or(0.0, |line| shaping::caret_x(text, line, caret) * scale),
        thickness * scale,
    )
}

/// The shape the pointer should take over `path`'s deepest node (ADR-0107). Innermost wins, and
/// at each node an explicit `cursor` property beats what the node is: a `text` with `on_link` over
/// a link's own words is a `pointer`, a `textfield` is `text`, a node that
/// [`ResolvedNode::takes_pointer`] is a `pointer`, and nothing else says anything, so the arrow is
/// what is left.
///
/// A `cursor` set on an ancestor still loses to a link inside it, since the walk meets the link
/// first. That is the order a card with `cursor = "grab"` and a link in its body wants.
pub fn cursor_under(path: &[&ResolvedNode], point: LogicalPoint, shaping: &ShapingHandle) -> CursorIcon {
    path.iter()
        .enumerate()
        .rev()
        .find_map(|(depth, node)| {
            // Validated when the pass resolved the node, so an error here cannot happen.
            if let Some(cursor) = fields::common::cursor.read(&node.properties).ok().flatten() {
                return Some(cursor);
            }
            let over_link = || {
                node.kind == "text"
                    && fields::text_flow::on_link.read(&node.properties).is_ok_and(|on_link| on_link.is_some())
                    && node_local(&path[..=depth], point)
                        .is_some_and(|local| link_under(node, local, shaping).is_some())
            };
            match node.kind {
                "textfield" => Some(CursorIcon::Text),
                _ if node.takes_pointer() || over_link() => Some(CursorIcon::Pointer),
                _ => None,
            }
        })
        .unwrap_or(CursorIcon::Default)
}

/// Whether a node with `id` is still under `root` outside mask subtrees, visible or not. The question a held
/// draft asks of the tree it was typed into (ADR-0108): identity, not geometry, so a field that
/// moved is still found and one that was removed is not.
///
/// A leaving node is not found, nor anything under it. The tree has already dropped it and only
/// its exit is still playing (ADR-0150), so a field inside one has nowhere to show a draft and its
/// callbacks belong to a subtree that is gone -- which is the removal this answers `false` for.
pub fn contains_node(root: &ResolvedNode, id: crate::layout::scene::NodeId) -> bool {
    !root.leaving && (root.id == id || root.content_children().any(|child| contains_node(child, id)))
}

/// The absolute (surface-local) rect of `path`'s last node, `None` for an empty path. It sums the
/// parent-relative origins; pass a prefix to recover an intermediate node's rect.
pub fn absolute_rect(path: &[&ResolvedNode]) -> Option<LogicalRect> {
    let last = path.last()?;
    let (x, y) = path.iter().fold((0.0, 0.0), |(x, y), node| (x + node.rect.x, y + node.rect.y));
    Some(LogicalRect { x, y, width: last.rect.width, height: last.rect.height })
}

pub fn path_to_node(root: &ResolvedNode, id: crate::layout::scene::NodeId) -> Option<Vec<&ResolvedNode>> {
    fn walk<'a>(node: &'a ResolvedNode, id: crate::layout::scene::NodeId, path: &mut Vec<&'a ResolvedNode>) -> bool {
        if !node.in_flow() {
            return false;
        }
        path.push(node);
        if node.id == id || node.content_children().any(|child| walk(child, id, path)) {
            return true;
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    walk(root, id, &mut path).then_some(path)
}

pub(crate) fn path_transform(path: &[&ResolvedNode]) -> Affine {
    let mut matrix = IDENTITY_AFFINE;
    for (depth, node) in path.iter().enumerate() {
        let Some(rect) = absolute_rect(&path[..=depth]) else { continue };
        if let Some(own) = node.paint_matrix(rect) {
            matrix = compose_affine(matrix, own);
        }
    }
    matrix
}

/// `point` in the untransformed space of `path`'s last node, relative to its top-left corner, or
/// `None` when the path is empty or a degenerate matrix paints nothing.
pub fn node_local(path: &[&ResolvedNode], point: LogicalPoint) -> Option<LogicalPoint> {
    local_in(absolute_rect(path)?, path_transform(path), point)
}

/// `point` mapped back through `matrix` (a [`path_transform`]) and made relative to `rect`, the
/// box it was taken with, or `None` when the matrix is degenerate.
pub(crate) fn local_in(rect: LogicalRect, matrix: Affine, point: LogicalPoint) -> Option<LogicalPoint> {
    let (x, y) = apply_affine(invert_affine(matrix)?, point.x, point.y);
    Some(LogicalPoint { x: x - rect.x, y: y - rect.y })
}

/// Whether `node` claims the pointer on its own box rather than passing through to lower siblings
/// when no child hits. Shares [`ResolvedNode::paints_solid`] and [`ResolvedNode::takes_input`] with
/// `layout::region::overlay_input_regions`, and also keeps explicit `hittable = true`, textfields,
/// hover/pointer/drop_hover/scroll/cursor targets and named keyboard controls.
fn claims_hit(node: &ResolvedNode) -> bool {
    matches!(node.properties.get("hittable"), Some(mlua::Value::Boolean(true)))
        || node.paints_solid()
        || node.takes_input()
        || node.kind == "textfield"
        || fields::common::hover.read(&node.properties).ok().flatten().is_some()
        || fields::common::pointer.read(&node.properties).ok().flatten().is_some()
        || fields::common::drop_hover.read(&node.properties).ok().flatten().is_some()
        || fields::common::cursor.read(&node.properties).ok().flatten().is_some()
        || crate::layout::node::signal_at(&node.properties, "scroll").is_some()
        || crate::layout::scene::is_named_control(node)
}

fn descend<'a>(
    node: &'a ResolvedNode,
    point: LogicalPoint,
    origin_x: f32,
    origin_y: f32,
    inherited: bool,
    path: &mut Vec<&'a ResolvedNode>,
) -> bool {
    // A leaving node is painted and nothing more (ADR-0150).
    if !node.in_flow() {
        return false;
    }
    let rect = node.at(origin_x, origin_y);
    // A transformed node is hit where it is painted: map the pointer back into its untransformed
    // space (ADR-0149), and hand that point down, since children paint under the same matrix.
    // A degenerate matrix (zero scale) paints nothing and takes nothing.
    let point = if let Some(matrix) = node.paint_matrix(rect) {
        let Some(inverse) = invert_affine(matrix) else {
            return false;
        };
        let (px, py) = apply_affine(inverse, point.x, point.y);
        LogicalPoint { x: px, y: py }
    } else {
        point
    };
    let hittable = node.hittable(inherited);
    // A `hittable = false` node claims nothing itself but stays on the path above a re-enabled descendant.
    let contains = match &node.paint {
        Some(PaintStyle::Box { radius, .. }) => radius.contains(rect, point),
        _ => rect.contains(point),
    };
    let inside = hittable && contains && (path.is_empty() || claims_hit(node));
    // Children are cut where paint cuts them: to the box under `clip = "box"`, else to the shape.
    let cuts_to_box = matches!(&node.paint, Some(PaintStyle::Box { clip: ClipShape::Box, .. }));
    let reach = !node.clips_children() || if cuts_to_box { rect.contains(point) } else { contains };
    if !contains && !reach {
        return false;
    }
    path.push(node);
    let child_hit =
        reach && node.painted_children().rev().any(|child| descend(child, point, rect.x, rect.y, hittable, path));
    if !inside && !child_hit {
        path.pop();
    }
    inside || child_hit
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::node::{ClipShape, Mask, MaskSource, MoveTween, StyleRun, TextAlign};
    use crate::text::shaping::ShapeRequest;
    use mlua::Value;

    // ---- cursor_under (ADR-0107) ----

    fn solid(kind: &'static str, rect: (f32, f32, f32, f32), children: Vec<ResolvedNode>) -> ResolvedNode {
        let mut node = ResolvedNode::test(kind, rect, children).with_clip(ClipShape::None);
        if let Some(PaintStyle::Box { background, .. }) = &mut node.paint {
            background.push((
                crate::layout::node::Fill::Color(crate::layout::node::Rgba { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }),
                crate::layout::node::Blend::Normal,
            ));
        }
        node
    }

    fn with(mut node: ResolvedNode, key: &'static str, value: Value) -> ResolvedNode {
        std::rc::Rc::make_mut(&mut node.properties).insert(key, value);
        node
    }

    fn function(lua: &mlua::Lua) -> Value {
        Value::Function(lua.create_function(|_, ()| Ok(())).unwrap())
    }

    /// ADR-0149: a scaled node is hit where it is painted. A 20px node scaled 2x about its
    /// centre covers 10px beyond its laid-out box on every side, and its children are found
    /// through the same inverse.
    #[test]
    fn a_scaled_node_takes_the_pointer_where_it_is_painted() {
        let mut scaled =
            solid("column", (100.0, 100.0, 20.0, 20.0), vec![solid("rect", (0.0, 0.0, 10.0, 20.0), vec![])]);
        scaled.transform.scale = (2.0, 2.0);
        let tree = ResolvedNode::test("panel", (0.0, 0.0, 400.0, 400.0), vec![scaled]);
        // Inside the painted box (90..130), outside the laid-out one (100..120).
        let path = hit_path(&tree, LogicalPoint { x: 92.0, y: 95.0 });
        assert_eq!(path.len(), 3, "the node and its left child, which paints over 90..110");
        assert_eq!(path[2].kind, "rect");
        assert_eq!(hit_path(&tree, LogicalPoint { x: 125.0, y: 105.0 }).len(), 2, "the right half has no child");
        assert_eq!(hit_path(&tree, LogicalPoint { x: 135.0, y: 105.0 }).len(), 1, "past the painted box");
        let mut flat = solid("column", (100.0, 100.0, 20.0, 20.0), vec![]);
        flat.transform.scale = (0.0, 1.0);
        let tree = ResolvedNode::test("panel", (0.0, 0.0, 400.0, 400.0), vec![flat]);
        assert_eq!(hit_path(&tree, LogicalPoint { x: 110.0, y: 110.0 }).len(), 1, "a zero scale takes nothing");
    }

    /// ADR-0259: the sibling painted on top takes the pointer where the two overlap.
    #[test]
    fn the_higher_z_sibling_takes_the_pointer_where_siblings_overlap() {
        let tree = |z: f32| {
            let mut first = solid("column", (0.0, 0.0, 20.0, 20.0), vec![]);
            first.z = z;
            let second = solid("rect", (10.0, 0.0, 20.0, 20.0), vec![]);
            ResolvedNode::test("panel", (0.0, 0.0, 400.0, 400.0), vec![first, second])
        };
        let top = |tree: &ResolvedNode| hit_path(tree, LogicalPoint { x: 15.0, y: 5.0 }).last().unwrap().kind;
        assert_eq!(top(&tree(0.0)), "rect", "equal z: the later sibling is on top");
        assert_eq!(top(&tree(1.0)), "column");
    }

    /// A child laid out past a `clip = "none"` parent is painted there, so it is hit there, with the
    /// parent still on its path for a handler to bubble to. A mask cuts paint to the box, so hit too.
    #[test]
    fn a_child_overflowing_an_unclipped_parent_is_hit_where_it_paints() {
        let parent = |clip| {
            let child = solid("rect", (30.0, 0.0, 10.0, 10.0), vec![]);
            let column = solid("column", (0.0, 0.0, 20.0, 20.0), vec![child]).with_clip(clip);
            ResolvedNode::test("panel", (0.0, 0.0, 400.0, 400.0), vec![column])
        };
        let tree = parent(ClipShape::None);
        let path = hit_path(&tree, LogicalPoint { x: 35.0, y: 5.0 });
        assert_eq!(path.iter().map(|n| n.kind).collect::<Vec<_>>(), ["panel", "column", "rect"]);
        assert_eq!(hit_path(&tree, LogicalPoint { x: 25.0, y: 5.0 }).len(), 1, "between them is nothing");

        let tree = parent(ClipShape::Box);
        assert_eq!(hit_path(&tree, LogicalPoint { x: 35.0, y: 5.0 }).len(), 1, "a clipping parent hides it");

        let mut tree = parent(ClipShape::None);
        let Some(PaintStyle::Box { mask, .. }) = &mut tree.children[0].paint else { unreachable!() };
        *mask = Some(Mask { source: MaskSource::Image("/m.png".into()), invert: false });
        assert_eq!(hit_path(&tree, LogicalPoint { x: 35.0, y: 5.0 }).len(), 1, "a masked parent hides it");
    }

    #[test]
    fn a_node_of_any_kind_with_a_handler_is_a_pointer_and_one_without_is_the_arrow() {
        let shaping = ShapingHandle::spawn();
        let lua = mlua::Lua::new();
        let handled = ResolvedNode::test(
            "row",
            (0.0, 0.0, 100.0, 20.0),
            vec![
                with(
                    ResolvedNode::test(
                        "column",
                        (0.0, 0.0, 50.0, 20.0),
                        vec![ResolvedNode::test("text", (0.0, 0.0, 30.0, 20.0), vec![])],
                    ),
                    "on_click",
                    function(&lua),
                ),
                ResolvedNode::test("column", (50.0, 0.0, 50.0, 20.0), vec![]),
            ],
        );
        let point = LogicalPoint { x: 10.0, y: 10.0 };
        assert_eq!(cursor_under(&hit_path(&handled, point), point, &shaping), CursorIcon::Pointer);
        let point = LogicalPoint { x: 60.0, y: 10.0 };
        assert_eq!(cursor_under(&hit_path(&handled, point), point, &shaping), CursorIcon::Default);
        assert_eq!(cursor_under(&[], point, &shaping), CursorIcon::Default, "off every node");

        let submit =
            with(ResolvedNode::test("column", (0.0, 0.0, 50.0, 20.0), vec![]), "submits_secure", Value::Boolean(true));
        let point = LogicalPoint { x: 10.0, y: 10.0 };
        assert_eq!(
            cursor_under(&hit_path(&submit, point), point, &shaping),
            CursorIcon::Pointer,
            "submits_secure = true"
        );
        let wheel = with(ResolvedNode::test("column", (0.0, 0.0, 50.0, 20.0), vec![]), "on_wheel", function(&lua));
        assert_eq!(cursor_under(&hit_path(&wheel, point), point, &shaping), CursorIcon::Pointer, "on_wheel only");
        let leaf = with(ResolvedNode::test("icon", (0.0, 0.0, 16.0, 16.0), vec![]), "on_drag", function(&lua));
        assert_eq!(cursor_under(&hit_path(&leaf, point), point, &shaping), CursorIcon::Pointer, "a leaf, on_drag only");
    }

    #[test]
    fn an_explicit_cursor_beats_what_the_node_is_and_the_innermost_one_wins() {
        let shaping = ShapingHandle::spawn();
        let lua = mlua::Lua::new();
        let disabled = with(
            with(ResolvedNode::test("column", (0.0, 0.0, 50.0, 20.0), vec![]), "on_click", function(&lua)),
            "cursor",
            Value::String(lua.create_string("not-allowed").unwrap()),
        );
        let field = ResolvedNode::test("textfield", (0.0, 0.0, 50.0, 20.0), vec![]);
        let handle = with(
            ResolvedNode::test(
                "row",
                (0.0, 0.0, 100.0, 20.0),
                vec![disabled, ResolvedNode::test("row", (50.0, 0.0, 50.0, 20.0), vec![field])],
            ),
            "cursor",
            Value::String(lua.create_string("grab").unwrap()),
        );
        let point = LogicalPoint { x: 10.0, y: 10.0 };
        assert_eq!(cursor_under(&hit_path(&handle, point), point, &shaping), CursorIcon::NotAllowed);
        let point = LogicalPoint { x: 60.0, y: 10.0 };
        assert_eq!(
            cursor_under(&hit_path(&handle, point), point, &shaping),
            CursorIcon::Text,
            "a field inside a grab handle is still a field"
        );
    }

    // ---- link_under (ADR-0106) ----

    fn styled_text(content: &str, runs: Vec<StyleRun>, align: TextAlign, width: f32) -> ResolvedNode {
        let mut node = ResolvedNode::test("text", (0.0, 0.0, width, 60.0), Vec::new());
        node.paint = Some(PaintStyle::Text {
            content: content.into(),
            runs,
            face: face(14.0, 0.0),
            color: crate::layout::node::Rgba { r: 1.0, g: 1.0, b: 1.0, a: 1.0 },
            align,
            elide: crate::layout::node::Elide::None,
            wrap: crate::layout::node::Wrap::None,
            max_lines: None,
            elided: false,
            widest_line: Some(0.0),
        });
        node
    }

    fn link(range: std::ops::Range<usize>, href: &str) -> StyleRun {
        StyleRun {
            range,
            bold: false,
            italic: false,
            underline: true,
            strikethrough: false,
            color: None,
            href: Some(href.to_string()),
        }
    }

    fn width_of(shaping: &ShapingHandle, text: &str) -> f32 {
        shaping
            .shape(ShapeRequest {
                letter_spacing: 0.0,
                font_weight: 400.0,
                italic: false,
                variations: Default::default(),
                text: text.to_string(),
                font_size: 14.0,
                line_height: 14.0 * 1.2,
                max_width: None,
                runs: Vec::new(),
                font: None,
            })
            .width
    }

    // ---- caret_at (ADR-0236) ----

    pub(crate) fn face(font_size: f32, letter_spacing: f32) -> Typeface {
        Typeface {
            font_size,
            line_height: font_size * 1.2,
            letter_spacing,
            font_weight: 400.0,
            italic: false,
            variations: Default::default(),
            font: None,
        }
    }

    fn field_paint(placeholder: &str, face: Typeface) -> PaintStyle {
        let white = crate::layout::node::Rgba { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
        PaintStyle::TextField {
            target: None,
            placeholder: placeholder.to_string(),
            masked: true,
            mask: "*".to_string(),
            caret: crate::layout::node::CaretStyle::plain(face.font_size, white),
            face,
            color: white,
            placeholder_color: white,
            align: TextAlign::Start,
            disabled: false,
            max_length: None,
            escape: crate::layout::node::Escape::Clear,
            multiline: None,
        }
    }

    #[test]
    fn a_press_puts_the_caret_on_the_boundary_nearest_it() {
        let shaping = ShapingHandle::spawn();
        let text = "hello";
        let mut field = ResolvedNode::test("textfield", (10.0, 0.0, 200.0, 28.0), Vec::new());
        field.paint = Some(field_paint("", face(14.0, 0.0)));
        let path = [&field];
        // The node sits at x = 10, and `point` is surface-local, so every press is offset by it.
        let at = |x: f32| caret_at(&path, LogicalPoint { x: 10.0 + x, y: 5.0 }, text, 0, &shaping);
        assert_eq!(at(-4.0), Some((0, false)), "a press left of the text lands before the first character");
        assert_eq!(at(width_of(&shaping, "hel") + 1.0), Some((3, false)), "just past the third character's midpoint");
        assert_eq!(at(width_of(&shaping, text) + 40.0), Some((text.len(), false)), "past the end is the end");
        let padded = field.clone().with_padding(20.0);
        let x = 30.0 + width_of(&shaping, "hel") + 1.0;
        let press = caret_at(&[&padded], LogicalPoint { x, y: 5.0 }, text, 0, &shaping);
        assert_eq!(press, Some((3, false)), "the line starts inside the padding, as paint starts it");

        field.transform.scale = (2.0, 1.0);
        field.transform.translate = (30.0, 0.0);
        let untransformed = LogicalPoint { x: 10.0 + width_of(&shaping, "hel") + 1.0, y: 5.0 };
        let (x, y) = apply_affine(field.transform.matrix(field.rect), untransformed.x, untransformed.y);
        assert_eq!(caret_at(&[&field], LogicalPoint { x, y }, text, 0, &shaping), Some((3, false)));

        // A moving field answers where it is painted, as a moving link does.
        field.transform = Default::default();
        field.movement = Some(Box::new(MoveTween::test((20.0, 0.0))));
        let (x, y) = apply_affine(path_transform(&[&field]), untransformed.x, untransformed.y);
        assert_ne!(x, untransformed.x, "the move has an offset to undo");
        assert_eq!(caret_at(&[&field], LogicalPoint { x, y }, text, 0, &shaping), Some((3, false)));
        assert_eq!(node_local(&[&field], LogicalPoint { x, y }).map(|p| p.x), Some(untransformed.x - 10.0));

        // A masked field never answers: its caret would say where the secret is (ADR-0064).
        let Some(PaintStyle::TextField { target, .. }) = field.paint.as_mut() else { unreachable!() };
        *target = Some(crate::layout::node::SecureSubmitTarget {
            capability: "session_lock".to_string(),
            action: "authenticate".to_string(),
            name: None,
        });
        assert_eq!(caret_at(&[&field], LogicalPoint { x: 12.0, y: 5.0 }, text, 0, &shaping), None);
    }

    /// A draft wider than its field slides to keep the caret bar inside it, scaling the bar's width with the line.
    #[test]
    fn a_long_draft_keeps_its_caret_bar_inside_the_field_at_scale_2() {
        let shaping = ShapingHandle::spawn();
        let text = "a draft much wider than the field";
        let shaped = field_line(text, &face(14.0, 0.0), &shaping).unwrap();
        let line = shaped.shaped.first();
        let left = field_line_left(text, line, TextAlign::Start, 0.0, 40.0, text.len(), 3.0, 2.0);
        let bar = left + shaping::caret_x(text, line.unwrap(), text.len()) * 2.0;
        assert!((bar + 3.0 * 2.0 - 40.0).abs() < 0.01, "the bar's right edge meets the field's: {bar}");
    }

    #[test]
    fn a_press_in_a_multiline_field_lands_on_the_row_under_it_through_its_scroll() {
        let shaping = ShapingHandle::spawn();
        let text = "hello\nhello";
        let mut paint = field_paint("", face(14.0, 0.0));
        let PaintStyle::TextField { multiline, .. } = &mut paint else { unreachable!() };
        let submit = crate::layout::node::SubmitKey::CtrlReturn;
        *multiline = Some(crate::layout::node::Multiline { min_lines: 1, max_lines: None, submit });
        let line = 14.0 * 1.2;
        let mut field = ResolvedNode::test("textfield", (10.0, 0.0, 200.0, line), Vec::new());
        field.paint = Some(paint);
        let x = 10.0 + width_of(&shaping, "he") + 1.0;
        let press = |field: &ResolvedNode, y: f32| caret_at(&[field], LogicalPoint { x, y }, text, 0, &shaping);
        assert_eq!(press(&field, 5.0), Some((2, false)), "\"he|llo\" on the first row");
        assert_eq!(press(&field, line + 5.0), Some((8, false)), "and on the second");
        field.scrolled = line;
        assert_eq!(press(&field, 5.0), Some((8, false)), "scrolled one row, the top of the box is the second row");
    }

    #[test]
    fn the_run_under_the_point_is_found_by_its_measured_width() {
        let shaping = ShapingHandle::spawn();
        let text = "see this page now";
        let node = styled_text(text, vec![link(4..13, "https://a/")], TextAlign::Start, 300.0);
        // To the link's end, never "see ": a trailing space is not measured.
        let end = width_of(&shaping, "see this page");
        let link_width = width_of(&shaping, "this page");
        assert_eq!(link_under(&node, LogicalPoint { x: 2.0, y: 5.0 }, &shaping), None, "on 'see'");
        assert_eq!(
            link_under(&node, LogicalPoint { x: end - link_width / 2.0, y: 5.0 }, &shaping),
            Some("https://a/".to_string())
        );
        assert_eq!(link_under(&node, LogicalPoint { x: end + 4.0, y: 5.0 }, &shaping), None, "on 'now'");
        assert_eq!(link_under(&node, LogicalPoint { x: 299.0, y: 5.0 }, &shaping), None, "past the end of the line");
    }

    #[test]
    fn a_link_on_the_second_line_is_found_at_its_line_and_not_the_first() {
        let shaping = ShapingHandle::spawn();
        let text = "first line\nsee this";
        let node = styled_text(text, vec![link(15..19, "https://b/")], TextAlign::Start, 300.0);
        let x = width_of(&shaping, "see ") + width_of(&shaping, "this") / 2.0;
        let step = 14.0 * 1.2;
        assert_eq!(link_under(&node, LogicalPoint { x, y: step / 2.0 }, &shaping), None, "first line, plain");
        assert_eq!(link_under(&node, LogicalPoint { x, y: step * 1.5 }, &shaping), Some("https://b/".to_string()));
        assert_eq!(link_under(&node, LogicalPoint { x, y: step * 2.5 }, &shaping), None, "below the last line");
    }

    fn kinds(path: &[&ResolvedNode]) -> Vec<&'static str> {
        path.iter().map(|node| node.kind).collect()
    }

    #[test]
    fn an_invisible_node_takes_its_whole_visible_subtree_out_of_the_path() {
        let mut hidden = solid("row", (0.0, 0.0, 100.0, 32.0), vec![solid("column", (10.0, 4.0, 20.0, 24.0), vec![])]);
        hidden.visible = false;
        let root = ResolvedNode::test("panel", (0.0, 0.0, 100.0, 32.0), vec![hidden]);
        assert_eq!(kinds(&hit_path(&root, LogicalPoint { x: 15.0, y: 10.0 })), ["panel"]);
    }

    #[test]
    fn a_hittable_false_overlay_passes_the_pointer_to_the_sibling_under_it() {
        let set = |mut node: ResolvedNode, value| {
            std::rc::Rc::make_mut(&mut node.properties).insert("hittable", Value::Boolean(value));
            node
        };
        let tree = |over: ResolvedNode| {
            let under = solid("under", (0.0, 0.0, 50.0, 32.0), vec![]);
            ResolvedNode::test("panel", (0.0, 0.0, 100.0, 32.0), vec![under, over])
        };
        let at = LogicalPoint { x: 25.0, y: 16.0 };
        let child = || solid("child", (0.0, 0.0, 50.0, 32.0), vec![]);
        let layer = solid("over", (0.0, 0.0, 50.0, 32.0), vec![child()]);
        assert_eq!(kinds(&hit_path(&tree(layer.clone()), at)), ["panel", "over", "child"], "default");
        assert_eq!(kinds(&hit_path(&tree(set(layer.clone(), false)), at)), ["panel", "under"], "subtree skipped");
        let revived = solid("over", (0.0, 0.0, 50.0, 32.0), vec![set(child(), true)]);
        assert_eq!(kinds(&hit_path(&tree(set(revived, false)), at)), ["panel", "over", "child"], "child re-enables");
        let bare = ResolvedNode::test("child", (0.0, 0.0, 50.0, 32.0), vec![]);
        let bare_revived = solid("over", (0.0, 0.0, 50.0, 32.0), vec![set(bare, true)]);
        assert_eq!(
            kinds(&hit_path(&tree(set(bare_revived, false)), at)),
            ["panel", "over", "child"],
            "unpainted child with explicit hittable = true re-enables"
        );
        assert!(hit_path(&set(tree(layer), false), at).is_empty(), "a root opts the surface out");
    }

    /// #189. A bare transparent container passes misses through to siblings underneath, while
    /// keeping itself on the path when a child hits; a transparent container with an input, hover,
    /// pointer, drop_hover, scroll, cursor or named-control property still claims its box.
    #[test]
    fn a_transparent_container_only_blocks_siblings_where_its_children_or_own_properties_claim_input() {
        let lua = mlua::Lua::new();
        let child = with(ResolvedNode::test("hit", (80.0, 0.0, 20.0, 20.0), vec![]), "on_click", function(&lua));
        let wrapper = ResolvedNode::test("wrap", (0.0, 0.0, 100.0, 20.0), vec![child]);
        let under = with(ResolvedNode::test("under", (0.0, 0.0, 100.0, 20.0), vec![]), "on_click", function(&lua));
        let root = ResolvedNode::test("panel", (0.0, 0.0, 100.0, 20.0), vec![under.clone(), wrapper]);
        assert_eq!(kinds(&hit_path(&root, LogicalPoint { x: 90.0, y: 10.0 })), ["panel", "wrap", "hit"]);
        assert_eq!(kinds(&hit_path(&root, LogicalPoint { x: 10.0, y: 10.0 })), ["panel", "under"]);

        crate::lua::signal::register(&lua, crate::lua::signal::DirtyFlag::new()).unwrap();
        let (scroll, ptr, drop_h): (Value, Value, Value) =
            lua.load(r#"return scroll("s"), pointer("p"), drop_hover("d")"#).eval().unwrap();
        let control = with(
            with(ResolvedNode::test("ctrl", (0.0, 0.0, 100.0, 20.0), vec![]), "on_key", function(&lua)),
            "accessible_name",
            Value::String(lua.create_string("Grid").unwrap()),
        );
        for over in [
            with(ResolvedNode::test("scroll", (0.0, 0.0, 100.0, 20.0), vec![]), "scroll", scroll),
            with(ResolvedNode::test("ptr", (0.0, 0.0, 100.0, 20.0), vec![]), "pointer", ptr),
            with(ResolvedNode::test("drop", (0.0, 0.0, 100.0, 20.0), vec![]), "drop_hover", drop_h),
            with(
                ResolvedNode::test("cur", (0.0, 0.0, 100.0, 20.0), vec![]),
                "cursor",
                Value::String(lua.create_string("grab").unwrap()),
            ),
            control,
        ] {
            let want = over.kind;
            let root = ResolvedNode::test("panel", (0.0, 0.0, 100.0, 20.0), vec![under.clone(), over]);
            assert_eq!(kinds(&hit_path(&root, LogicalPoint { x: 10.0, y: 10.0 })), ["panel", want]);
        }
    }
}
