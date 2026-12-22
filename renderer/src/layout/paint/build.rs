//! Flattens a resolved tree into a [`DisplayList`], without a canvas or GL context.
//!
//! `node::paint_style` parses during `Scene::apply`; [`build_node`] reads typed data only. Drawing
//! is parent-then-child tree order (ADR-0023), and invisible subtrees draw nothing.
//!
//! `ResolvedNode.rect` is parent-relative, so [`build_node`] accumulates an absolute origin as it
//! descends instead of trusting `rect.x`/`rect.y` as already-absolute.

use rustc_hash::FxHashMap;

use crate::layout::node::shape::inset;
use crate::layout::node::{
    self, Blend, BorderColor, BorderPaint, CaretStyle, ClipShape, EdgeInsets, Fill, PaintStyle, PathData, PathOp,
    Radii, Rgba, Ring, Segment, StyleRun,
};

use crate::geometry::{LogicalRect, PhysicalRect, snap_to_physical};
use crate::image::Fit;
use crate::layout::scene::{NodeId, ResolvedNode};
use crate::text::shaping::{FIT_SLACK, ShapingHandle};

mod pixels;

use super::{
    DisplayList, Draw, DrawCmd, LayerShader, SamplerOwner, ShaderRole, UNCLIPPED, command_bounds, grow, grow_y,
    shadow_reach, shadow_rect,
};
use pixels::{
    affine_in_pixels, blended, fade, fade_border, fade_fill, in_buffer_pixels, layer_bounds, physical_blur,
    physical_edge, push_fill, ring_cmd, scaled, split_fill_and_border,
};

/// Focused field and draw-safe content. Masked fields carry only destination and character count,
/// never secret bytes (`shared::SecureBuffer::expose_secret`, ADR-0005). Plain fields use `NodeId`,
/// not a box: when a notification moved a field, box-keyed focus lost its caret while keystrokes
/// continued landing in the buffer; a replacement field could also inherit its text (ADR-0099).
pub enum FieldFocus<'a> {
    Masked {
        id: NodeId,
        target: &'a node::SecureSubmitTarget,
        /// `shared::SecureBuffer::grapheme_count`.
        filled: usize,
        /// [`node::SlotLevels`].
        slots: &'a [node::SlotLevel],
        /// The typed text, only while the field is `masked = false`; drawn instead of the mask.
        revealed: Option<&'a str>,
    },
    Plain {
        /// Focused node, stable across movement, resizing, and inserted siblings.
        id: NodeId,
        text: &'a str,
        /// `(anchor, caret)` byte offsets into `text` and `upstream` ([`crate::layout::field_rows::row_of`])
        /// while the field takes keys, `None` when it does not, which is what hides the caret (ADR-0108).
        caret: Option<(usize, usize, bool)>,
        /// The blink's phase: off hides the bar alone, so the selection and the line's scroll to
        /// the caret hold still.
        caret_on: bool,
    },
    Composing {
        id: NodeId,
        text: &'a str,
        selection: (usize, usize),
        preedit: &'a str,
        cursor: (i32, i32),
        caret_on: bool,
    },
}

/// Flattens `root` without touching a canvas or GL context.
#[cfg(test)]
pub fn build(root: &ResolvedNode, scale: f32, focus: Option<&FieldFocus>) -> DisplayList {
    build_with_control(root, scale, focus.map(std::slice::from_ref).unwrap_or_default(), None, &test_shaping())
}

/// One shaping worker per test thread for [`build`], whose callers resolved against their own.
#[cfg(test)]
fn test_shaping() -> ShapingHandle {
    thread_local!(static SHAPING: ShapingHandle = ShapingHandle::spawn());
    SHAPING.with(ShapingHandle::clone)
}

/// `shaping` measures the labels fitting left to paint (#197): the same request
/// `text::atlas::TextPainter::draw_text` makes, so the draw finds it in the memo.
pub fn build_with_control(
    root: &ResolvedNode,
    scale: f32,
    focus: &[FieldFocus],
    control: Option<NodeId>,
    shaping: &ShapingHandle,
) -> DisplayList {
    let mut commands = Vec::new();
    let frame = (UNCLIPPED, scaled(root.rect, scale));
    build_node(root, 0.0, 0.0, scale, frame, 1.0, focus, None, control, shaping, &mut commands);
    DisplayList { commands }
}

/// One node, then its children in paint order. Origins accumulate parent-relative rects to an
/// absolute position.
// ponytail: keep the ten scalar/context arguments; a wrapper would only bag them for one caller.
#[allow(clippy::too_many_arguments)]
fn build_node(
    node: &ResolvedNode,
    origin_x: f32,
    origin_y: f32,
    scale: f32,
    (clip, surface): (PhysicalRect, LogicalRect),
    inherited_opacity: f32,
    focus: &[FieldFocus],
    slots: Option<&Shown>,
    control: Option<NodeId>,
    shaping: &ShapingHandle,
    out: &mut Vec<DrawCmd>,
) {
    if !node.visible {
        return;
    }
    // An unlit `filled` or `cursor` is built like a lit one and its commands dropped after, so the build
    // costs the same whatever is typed.
    let before = out.len();
    let shown = slots.and_then(|slots| slots.0.get(&node.id).copied()).unwrap_or(1.0);

    let rect = node.at(origin_x, origin_y);
    // The list is in buffer pixels; everything this walk reasons with stays logical until here.
    let px = scaled(rect, scale);
    let cmd = |clip: PhysicalRect, draw: Draw| DrawCmd { rect: px, clip, draw: in_buffer_pixels(draw, scale) };

    // Snap this box and intersect it with ancestor clips. Wrapped text is already rewritten by
    // `fit_text_to_box`; this remains a backstop for unwrapped overflow. Clips stay rectangular
    // here; `clip = "rounded"` creates a grouped mask below.
    //
    // ponytail: `layout::hit` intersects the same rectangles but knows nothing about the arc, so a
    // pill's corner is outside its fill yet still takes a click (four pixels on a 34px control),
    // and a scoop's cut-out still takes the click and counts as input.
    // Upgrade path: hit testing should share this walk instead of a second copy of the rule.
    // The group matrix moves what is inside it, not the ancestors' clip or surface bound, so both
    // enter pre-matrix.
    // ponytail: a layer or shader inside a group gets only the rounded mapped clip, so a rotated child is cut by a bounding box.
    let outer = clip;
    let matrix = node.paint_matrix(rect).map(|matrix| affine_in_pixels(matrix, scale));
    let (parent_clip, surface) = match matrix.and_then(node::invert_affine) {
        Some(inverse) => (
            // An empty clip stays empty: `transformed` would flip its inverted corners into a real rect.
            if clip.is_empty() { clip } else { super::transformed(inverse, clip) },
            node::transformed_bounds(inverse, surface),
        ),
        None => (clip, surface),
    };
    // An outline reaching past the box paints there too; children stay cut to the box.
    let bounds = match &node.paint {
        Some(PaintStyle::Box { radius, .. }) => radius.bounds(rect),
        // Glyph ink passes the advances: a descender under a tight line, an italic's overhang. Text
        // wider than its box stops at the box's width.
        // ponytail: one em of room; upgrade: the shaped ink extents. An empty box draws nothing.
        Some(PaintStyle::Text { content, runs, face, widest_line, .. })
            if !snap_to_physical(rect, scale).is_empty() =>
        {
            let (room, cut) = (grow(rect, face.font_size), grow_y(rect, face.font_size));
            let [wide, narrow] = [room, cut].map(|bounds| parent_clip.intersect(snap_to_physical(bounds, scale)));
            // Measured only where the answer shows: a clip it changes (a hidden row's is empty either
            // way), or an effect's layer.
            let shows = wide != narrow && !(wide.is_empty() && narrow.is_empty());
            let widest = widest_line.or_else(|| {
                (shows || node.layout_style.effect.layers()).then(|| {
                    let lines = shaping.quiet().shape_lines(
                        content,
                        &node::font_runs(runs),
                        face.shaping_style(),
                        face.font.as_ref(),
                        None,
                    );
                    lines.iter().fold(0.0, |widest, (_, line)| line.width.max(widest))
                })
            });
            match widest.is_none_or(|widest| widest <= node.content_box(rect).width + FIT_SLACK) {
                true => room,
                false => cut,
            }
        }
        _ => rect,
    };
    let clip = parent_clip.intersect(snap_to_physical(bounds, scale));
    let child_clip =
        if node.clips_children() { parent_clip.intersect(snap_to_physical(rect, scale)) } else { parent_clip };
    let effect = &node.layout_style.effect;
    let read = snap_to_physical(
        grow(bounds, reach(effect.backdrop).max(shader_padding(effect.backdrop_shader.as_deref()))),
        scale,
    );
    let opacity = inherited_opacity * node.opacity * if shown > 0.0 { shown } else { 1.0 };
    // A shader's layer composites at `opacity`, so what it reads draws whole and fades once, after
    // the program (#117). At 0 the subtree stays at 0: nothing in it draws or captures.
    let held = if effect.shader.is_some() && opacity > 0.0 { 1.0 } else { opacity };
    let layers = match &node.paint {
        Some(PaintStyle::Box { background, .. }) => background.as_slice(),
        _ => &[],
    };
    // ADR-0254 decision 2, ADR-0260. An opaque box draws as it did in either mode.
    let (radius, opaque, boxed) = match &node.paint {
        Some(PaintStyle::Box { radius, mask, .. }) => {
            // One opaque normal layer anywhere leaves the box opaque: a blended pixel over an
            // opaque one stays opaque. A blended node shows what is under it.
            let opaque = layers
                .iter()
                .any(|(fill, blend)| *blend == Blend::Normal && matches!(fill, Fill::Color(c) if c.a >= 1.0))
                && effect.blend == Blend::Normal
                && mask.is_none()
                && effect.blur == 0.0
                && effect.shader.is_none()
                && opacity >= 1.0;
            (radius.clone(), opaque, !opaque && !effect.content_shadow)
        }
        _ => (Radii::default(), false, false),
    };
    // A gradient cannot draw a scoop or a `shape`, so their box shadow is their silhouette's.
    let casts = !effect.shadows.is_empty() && (boxed || (opaque && radius.analytic()));
    // Like a shadow, a ring paints past the box: its own clip and the layer both reach out to it.
    let ring = match &node.paint {
        Some(PaintStyle::Box { ring: Some(ring), .. }) if ring.width > 0.0 && ring.color.a > 0.0 => Some(*ring),
        _ => None,
    };
    let ring_pad = ring.map_or(0.0, |ring| (ring.offset + ring.width).max(0.0));
    let ring_box = ring.map(|_| snap_to_physical(grow(bounds, ring_pad), scale));
    // Cloned only when shadows must be stripped for a separate pass or when opening a layer.
    let shadowless = casts.then(|| node::Effect { shadows: Vec::new(), ..effect.clone() });
    let layered = shadowless.as_ref().unwrap_or(effect);
    let own = layer_bounds(rect, bounds, layered, scale);
    let reach = if casts && radius.analytic() {
        effect
            .shadows
            .iter()
            .fold(own, |reach, shadow| reach.union(snap_to_physical(shadow_reach(rect, *shadow), scale)))
    } else if effect.layers() {
        layer_bounds(rect, bounds, effect, scale)
    } else {
        child_clip
    };
    let reach = ring_box.map_or(reach, |ring_box| reach.union(ring_box));
    // A backdrop shader's padding can reach back into the clip from a box that is itself outside it.
    let padded_read =
        shader_padding(effect.backdrop_shader.as_deref()) > 0.0 && !parent_clip.intersect(read).is_empty();
    // A box just scrolled out still casts the shadow reaching back in, and a text its ink; one whose shadow is out still draws.
    if parent_clip.intersect(reach).is_empty() && clip.is_empty() && !padded_read {
        return;
    }

    // `node::paint_style` already decided the draw. An unrecognised kind stays transparent, which
    // avoids the passwordless black lock screen ADR-0052 decision 3 rejects. Opacity is baked into
    // the list because ADR-0063 skips unchanged lists; applying it in `execute` would be invisible.
    // A fully clipped node draws nothing, and its children cut to its box return on their own.
    let grid = match &node.paint {
        Some(PaintStyle::TextField { target: Some(target), masked: true, slots: Some(style), .. }) => {
            node.children.first().map(|grid| (grid, Shown::of(node.id, target, grid, style, focus)))
        }
        _ => None,
    };
    let draw = if clip.is_empty() || grid.is_some() { None } else { draw_for(node, rect, scale, held, focus) };

    // A transformed node paints itself and its subtree as one group under its matrix
    // (ADR-0149), so the group is built into `out` and lifted out of it afterwards. Coordinates
    // inside stay the untransformed absolute ones this walk computes; the matrix is about the
    // node's absolute origin, so the canvas maps them at draw time. Scissors inside follow the
    // matrix too, femtovg's own rule, which is right for the node's own box.
    let start = out.len();
    let (x, y) = (rect.x, rect.y);
    let mask = match &node.paint {
        Some(PaintStyle::Box { mask: Some(mask), .. }) => Some(mask),
        _ => None,
    };
    // Outside the node's own offscreen, which holds nothing to read (ADR-0256).
    if let Some(PaintStyle::Box { radius, .. }) = &node.paint
        && effect.paints_backdrop()
        && opacity > 0.0
        && (!clip.is_empty() || padded_read)
    {
        let shader = effect
            .backdrop_shader
            .as_deref()
            .map(|shader| layer_shader(shader.clone(), radius.clone(), scale, (node.id, ShaderRole::Backdrop)));
        if effect.desktop {
            super::DESKTOP_READS.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let draw = Draw::Backdrop {
            sigma: effect.backdrop,
            tone: effect.backdrop_tone,
            radius: radius.clone(),
            alpha: opacity,
            shader,
            mask: effect
                .backdrop_mask
                .as_deref()
                .map(|mask| (mask.clone(), (physical_edge(rect.width, scale), physical_edge(rect.height, scale)))),
            desktop: effect.desktop.then_some(node.id),
        };
        out.push(cmd(parent_clip.intersect(read), draw));
    }
    // CSS `mix-blend-mode` blends the element's own shadows with it, never its backdrop filter.
    let group = out.len();
    // After the backdrop: CSS's backdrop is what precedes the element, and its shadow is part of it.
    if casts {
        // A blended node's shadows land in its layer.
        let alpha = if effect.blend == Blend::Normal { opacity } else { held };
        let faded = effect.shadows.iter().map(|shadow| node::Shadow { color: fade(shadow.color, alpha), ..*shadow });
        if radius.analytic() {
            // CSS paints the first layer on top, so the last draws first.
            for shadow in faded.rev() {
                let draw = Draw::Shadow { shadow, radius: radius.clone(), knockout: boxed };
                out.push(blended(shadow.blend, cmd(parent_clip.intersect(reach), draw)));
            }
        } else {
            let effect = node::Effect { shadows: faded.collect(), ..node::Effect::default() };
            let black = vec![Fill::Color(Rgba { r: 0.0, g: 0.0, b: 0.0, a: 1.0 })];
            let fill = Draw::Box {
                background: black,
                radius: radius.clone(),
                border: BorderPaint::default(),
                widths: EdgeInsets::default(),
                dash: node::StrokeDash::default(),
            };
            let draw = Draw::Layer {
                effect: Box::new(effect),
                shader: None,
                silhouette: true,
                alpha: 1.0,
                commands: vec![cmd(clip, fill)],
            };
            out.push(cmd(parent_clip.intersect(reach), draw));
        }
    }
    let body = if effect.blend == Blend::Normal { out.len() } else { group };
    // Above every background layer, under the children and the border (ADR-0331); the first layer is on top.
    let insets: Vec<DrawCmd> = match &node.paint {
        Some(PaintStyle::Box { radius, widths, .. }) if !clip.is_empty() => effect
            .inset
            .iter()
            .rev()
            .map(|shadow| {
                let shadow = node::Shadow { color: fade(shadow.color, held), ..*shadow };
                blended(shadow.blend, cmd(clip, Draw::InsetShadow { shadow, radius: radius.clone(), widths: *widths }))
            })
            .collect(),
        _ => Vec::new(),
    };
    let blends_layers = layers.iter().any(|(_, blend)| *blend != Blend::Normal);
    // ponytail: a negative spread pulls in content from further out than this. Upgrade path:
    // invert `shadow_rect` about the box.
    // A layered node's blur, shadow or shader can read pixels outside `surface` back into it, so
    // nested layers in its subtree keep that reach too.
    let surface = if layered.layers() {
        let pad = layered.shadows.iter().fold(ring_pad, |pad, shadow| {
            pad.max(self::reach(shadow.blur / 2.0) + shadow.offset.0.abs().max(shadow.offset.1.abs()))
        });
        let pad = pad.max(self::reach(layered.blur)).max(shader_padding(layered.shader.as_deref()));
        grow(surface, pad * scale)
    } else {
        surface
    };
    match rounded_clip(node) {
        // A mask covers the node's own paint too, as Qt's `OpacityMask` covers its item (ADR-0255).
        radius if mask.is_some() => {
            let (fill, border) = split_fill_and_border(draw);
            let mut inner = Vec::new();
            if let Some(fill) = fill {
                push_fill(&mut inner, cmd(clip, fill), layers);
            }
            inner.extend(insets);
            for child in node.painted_children() {
                build_node(child, x, y, scale, (clip, surface), held, focus, slots, control, shaping, &mut inner);
            }
            inner.extend(border.map(|draw| cmd(clip, draw)));
            if !inner.is_empty() {
                let draw = if let Some(mask_node) = node.mask_child() {
                    let mut commands = Vec::new();
                    build_node(mask_node, x, y, scale, (clip, surface), 1.0, &[], None, None, shaping, &mut commands);
                    let split = commands.len();
                    commands.extend(inner);
                    Draw::NodeMask {
                        invert: mask.is_some_and(|mask| mask.invert),
                        radius: radius.unwrap_or_default(),
                        split,
                        commands,
                    }
                } else {
                    let box_px = (physical_edge(rect.width, scale), physical_edge(rect.height, scale));
                    let mask = mask.cloned().map(|mask| (mask, box_px));
                    Draw::Clipped { radius: radius.unwrap_or_default(), mask, commands: inner }
                };
                out.push(cmd(clip, draw));
            }
        }
        None => {
            // The border draws over an inset shadow and a blended layer, so such a box paints fill, inset, border.
            let (draw, border) =
                if insets.is_empty() && !blends_layers { (draw, None) } else { split_fill_and_border(draw) };
            if let Some(draw) = draw {
                // ponytail: ink can pass a tight line box, so a field clips to one em of vertical room; upgrade: the shaped ink extents.
                let clip = match &draw {
                    // A multiline field's scrolled rows stop at its box; a `text` has its room in `bounds`.
                    Draw::Text { face, wrap: None, .. }
                        if !clip.is_empty() && matches!(node.paint, Some(PaintStyle::TextField { .. })) =>
                    {
                        parent_clip.intersect(snap_to_physical(grow_y(rect, face.font_size), scale))
                    }
                    _ => clip,
                };
                // Glyphs lay out inside `padding`; the clip stays the border box's.
                let fill = match &draw {
                    Draw::Text { .. } => DrawCmd { rect: scaled(node.content_box(rect), scale), ..cmd(clip, draw) },
                    _ => cmd(clip, draw),
                };
                push_fill(out, fill, layers);
            }
            out.extend(insets);
            out.extend(border.map(|draw| cmd(clip, draw)));
            for child in node.painted_children() {
                build_node(child, x, y, scale, (child_clip, surface), held, focus, slots, control, shaping, out);
            }
            if let Some((grid, shown)) = &grid {
                build_node(grid, x, y, scale, (child_clip, surface), held, &[], Some(shown), None, shaping, out);
            }
        }
        // Rounded order: fill, masked subtree, border. A child reaching the arc would
        // cover a border painted first.
        Some(radius) => {
            let (fill, border) = split_fill_and_border(draw);
            if let Some(fill) = fill {
                push_fill(out, cmd(clip, fill), layers);
            }
            out.extend(insets);
            let mut inner = Vec::new();
            for child in node.painted_children() {
                build_node(child, x, y, scale, (clip, surface), held, focus, slots, control, shaping, &mut inner);
            }
            // A leaf has nothing to clip, so avoid the render target and composite.
            if !inner.is_empty() {
                out.push(cmd(clip, Draw::Clipped { radius, mask: None, commands: inner }));
            }
            if let Some(border) = border {
                out.push(cmd(clip, border));
            }
        }
    }
    if let (Some(ring), Some(ring_box)) = (ring, ring_box) {
        let ring = Ring { color: fade(ring.color, held), ..ring };
        out.extend(ring_cmd(rect, &radius, ring, parent_clip.intersect(ring_box), scale));
    }
    if control == Some(node.id)
        && node.layout_style.focus_ring
        && rect.width >= 4.0
        && rect.height >= 4.0
        && !clip.is_empty()
    {
        // Two-tone so it shows on any background: white on the edge, black just inside it.
        let white = Rgba { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
        let black = Rgba { r: 0.0, g: 0.0, b: 0.0, a: 1.0 };
        out.extend(ring_cmd(rect, &radius, Ring { width: 2.0, color: white, offset: -2.0 }, clip, scale));
        out.extend(ring_cmd(rect, &radius, Ring { width: 2.0, color: black, offset: -4.0 }, clip, scale));
    }
    if layered.layers() && out.len() > body {
        let commands: Vec<DrawCmd> = out.drain(body..).collect();
        // A transformed child overflowing the box keeps the overflow it has without the layer.
        let bounds = commands.iter().map(command_bounds).filter(|r| !r.is_empty()).fold(own, PhysicalRect::union);
        let target = snap_to_physical(surface, 1.0);
        let mut layered = shadowless.unwrap_or_else(|| effect.clone());
        let shader =
            layered.shader.take().map(|shader| layer_shader(*shader, radius, scale, (node.id, ShaderRole::Effect)));
        let alpha = if shader.is_some() { opacity } else { 1.0 };
        let draw = Draw::Layer { effect: Box::new(layered), shader, silhouette: false, alpha, commands };
        out.push(cmd(parent_clip.intersect(bounds).intersect(target), draw));
    }
    if let Some(matrix) = matrix {
        let commands: Vec<DrawCmd> = out.drain(start..).collect();
        // Not through `cmd`: `in_buffer_pixels` skips scale 1, and the matrix is already in pixels.
        out.push(DrawCmd { rect: px, clip: outer, draw: Draw::Transformed { matrix, commands } });
    }
    if shown <= 0.0 {
        out.truncate(before);
    }
}

/// How much of each slot's `filled` and `cursor` shows, by node: the one place the typed count meets the
/// tree. Overwritten when the build is done with it.
struct Shown(FxHashMap<NodeId, f32>);

impl Shown {
    /// `node::mask_slots::expand` put them last in each slot. Without the keyboard none shows.
    fn of(
        field: NodeId,
        declared: &node::SecureSubmitTarget,
        grid: &ResolvedNode,
        style: &node::SlotStyle,
        focus: &[FieldFocus],
    ) -> Self {
        let masked = focus.iter().find_map(|focus| match focus {
            FieldFocus::Masked { id, target, filled, slots, .. }
                if *id == field && target.matches_declared(declared) =>
            {
                Some((*slots, *filled))
            }
            _ => None,
        });
        let (levels, next) = masked.unwrap_or((&[], usize::MAX));
        // Room for all, so no growth leaves a copy behind.
        let mut shown = FxHashMap::with_capacity_and_hasher(2 * grid.children.len(), Default::default());
        for (index, slot) in grid.children.iter().enumerate() {
            let mut over = slot.children.iter().rev();
            if let Some(cursor) = style.cursor.then(|| over.next()).flatten() {
                shown.insert(cursor.id, if index == next { 1.0 } else { 0.0 });
            }
            if let Some(filled) = over.next() {
                shown.insert(filled.id, levels.get(index).map_or(0.0, |level| level.shown));
            }
        }
        Self(shown)
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.0.values_mut().for_each(|shown| *shown = 0.0);
        std::hint::black_box(&mut self.0);
    }
}

/// The non-zero radii of a node whose children use a rounded clip.
fn rounded_clip(node: &ResolvedNode) -> Option<Radii> {
    match &node.paint {
        Some(PaintStyle::Box { clip: ClipShape::Rounded, radius, .. }) if !radius.is_zero() => Some(radius.clone()),
        _ => None,
    }
}

/// Converts a node's parsed paint to a draw. `scale` supplies physical image size and `focus`
/// supplies field content; malformed properties already failed `Scene::apply`.
///
/// Takes the node rather than its `paint`, because an `image` reads three things off it (the
/// paint, the source it last had a texture for, and any dissolve crossing between them), and the
/// pass supplies only the geometry.
fn draw_for(node: &ResolvedNode, rect: LogicalRect, scale: f32, opacity: f32, focus: &[FieldFocus]) -> Option<Draw> {
    let node_id = node.id;
    let retained = node.displayed_source.as_deref();
    let dissolve = node.dissolve.as_deref();
    match node.paint.as_ref()? {
        PaintStyle::Path(path) => Some(Draw::Path(
            node::VectorPath {
                fill: path.fill.as_ref().map(|fill| fade_fill(fill, opacity)),
                stroke: path.stroke.as_ref().map(|fill| fade_fill(fill, opacity)),
                ..path.clone()
            },
            scale,
        )),
        // The shared paint of `rect`/`row`/`column` and all four surface roles: background
        // fill, then borders. `clip` is not read here: it decides what this node's *children* are
        // cut to, `build_node`'s question, not this one's.
        PaintStyle::Box { background, radius, border, widths, dash, .. } => Some(Draw::Box {
            background: background.iter().map(|(fill, _)| fade_fill(fill, opacity)).collect(),
            radius: radius.clone(),
            border: fade_border(border, opacity),
            widths: *widths,
            dash: dash.clone(),
        }),

        // `text`: `content` through `TextPainter`, at `rect`, coloured by `foreground`. `elide`,
        // `wrap` and `max_lines` are absent on purpose: `Scene::apply` already rewrote `content` to
        // the string that fits (ellipsized, or line-broken with `\n`) once the box width is known.
        PaintStyle::Text { content, runs, face, color, align, .. } => Some(Draw::Text {
            content: content.clone(),
            runs: runs
                .iter()
                .map(|run| StyleRun { color: run.color.map(|c| fade(c, opacity)), ..run.clone() })
                .collect(),
            face: face.clone(),
            color: fade(*color, opacity),
            opacity,
            align: *align,
            centered: false,
            caret: None,
            caret_on: false,
            caret_style: CaretStyle::plain(face.font_size, fade(*color, opacity)),
            wrap: None,
            scale,
        }),

        // Icons use `Contain` and the shorter edge: `size` is a bounding-box diameter.
        PaintStyle::Icon { names, color } => Some(Draw::Icon {
            names: names.clone(),
            px: physical_edge(rect.width.min(rect.height), scale),
            alpha: opacity,
            color: *color,
        }),

        // Image source and fit (ADR-0054 decision 3). Empty source draws nothing; both physical
        // edges enter the cache because `Cover` may scale an SVG past the shorter edge (ADR-0122).
        // `retained` is what goes *under* the draw, and it is one of two things: mid-dissolve the
        // picture being crossed away from, otherwise the one the node is still covering a decoding
        // source with. One field because the node is never doing both: `displayed_source` has
        // already moved on to `source` by the time a dissolve starts.
        PaintStyle::Image { source, fit, load, retain, transition, source_blur, radius, wants_size, playing } => {
            (!source.is_empty()).then(|| {
                // What goes under the draw. Dropped once the node draws what it names: an equal pair in
                // the list would be one more thing to compare, and its disappearance ends the cover.
                let cover = match dissolve {
                    Some(dissolve) => Some(dissolve.from.clone()),
                    None => retained.filter(|_| *retain).filter(|last| *last != source.as_str()).map(str::to_string),
                };
                let has_cover = cover.is_some();
                Draw::Image {
                    node: node_id,
                    // Mid-dissolve the node draws the run's own destination, not whatever a later pass
                    // has since resolved: a third source arriving would otherwise drop the picture this
                    // run is halfway to and cross to one with no texture yet (ADR-0183).
                    source: dissolve.map_or_else(|| source.clone(), |dissolve| dissolve.to.clone()),
                    fit: *fit,
                    box_px: (physical_edge(rect.width, scale), physical_edge(rect.height, scale)),
                    alpha: opacity,
                    load: *load,
                    retained: cover,
                    shader: dissolve.and_then(|dissolve| {
                        dissolve.spec.shader.clone().map(|path| {
                            (
                                path,
                                dissolve.spec.params.clone(),
                                sampler_files(&dissolve.spec.images, (node_id, ShaderRole::Transition)),
                            )
                        })
                    }),
                    dissolve: match dissolve {
                        Some(dissolve) => Some(dissolve.progress),
                        // A declared transition still covering a gap opens its cross *here*, at zero,
                        // before anything has proved the incoming texture exists, because asking for
                        // the draw is the only way to prove it (ADR-0183). Drawing the incoming at full
                        // alpha on that frame and starting the cross on the next one shows it whole,
                        // snaps back to the outgoing, and only then crosses.
                        None => (transition.is_some() && has_cover).then_some(0.0),
                    },
                    // A tile's texel is a logical px, a fitted picture's a buffer px.
                    blur_px: physical_blur(*source_blur, if *fit == Fit::Tile { 1.0 } else { scale }),
                    radius: radius.clone() * scale,
                    wants_size: *wants_size,
                    playing: *playing,
                }
            })
        }

        // A `textfield` shows its placeholder until focused, then one mask character per typed
        // character. Wrong-password feedback costs a two-second `pam_fail_delay`; three failures
        // trigger `pam_faillock` and a ten-minute lockout. `retarget_secure_submit` zeroizes the
        // buffer on focus changes, so only the focused field can show typed state.
        PaintStyle::TextField {
            target,
            placeholder,
            placeholder_color,
            caret: bar,
            mask,
            masked,
            face,
            color,
            align,
            multiline,
            ..
        } => {
            // The first entry for this node wins: the focused field, then any parked draft. Another
            // node's focus, masked or not, leaves this one to its parked draft or placeholder.
            let (content, caret, caret_on, runs, is_placeholder) = focus
                .iter()
                .find_map(|field| match field {
                    // An empty masked field remains a prompt.
                    FieldFocus::Masked { id, target: focused, filled, revealed, .. }
                        if *filled > 0
                            && *id == node_id
                            && target.as_ref().is_some_and(|declared| focused.matches_declared(declared)) =>
                    {
                        // ponytail: revealed text is ordinary display text (PAM's `echo` says it may be
                        // seen), so it is copied into this list, the shaping caches and the frame unscrubbed;
                        // only masked input is kept out (ADR-0005). Upgrade: a zeroizing draw if that changes.
                        // Revealed text scrolls to its end, where typing lands, with the bar still hidden.
                        let (content, scroll_end) = match revealed {
                            Some(text) if !*masked => (text.to_string(), Some((text.len(), text.len(), false))),
                            _ => (mask.repeat(*filled), None),
                        };
                        Some((content, scroll_end, false, Vec::new(), false))
                    }
                    // Empty focused fields show the placeholder rather than a bare caret (ADR-0135):
                    // the caret-only rule hid the prompt of every `autofocus` field, which holds the
                    // keyboard from the first frame. Keep `target.is_none()` beside the id: the same
                    // node may gain `secure_submit`, and a masked field must never draw plain text.
                    FieldFocus::Composing { id, text, selection, preedit, cursor, caret_on }
                        if *id == node_id && target.is_none() =>
                    {
                        let (content, preedit_range, caret) =
                            super::compose_preedit(text, *selection, preedit, *cursor);
                        let scroll_caret =
                            Some(caret.map_or((preedit_range.end, preedit_range.end, false), |(a, b)| (a, b, false)));
                        let runs = vec![StyleRun {
                            range: preedit_range,
                            bold: false,
                            italic: false,
                            underline: true,
                            strikethrough: false,
                            color: None,
                            href: None,
                        }];
                        Some((content, scroll_caret, *caret_on && caret.is_some(), runs, false))
                    }
                    FieldFocus::Plain { id, text, caret, caret_on } if *id == node_id && target.is_none() => {
                        Some(match text.is_empty() && !placeholder.is_empty() {
                            true => (placeholder.clone(), None, false, Vec::new(), true),
                            // The draft remains visible without a caret (ADR-0108).
                            false => (text.to_string(), *caret, *caret_on, Vec::new(), false),
                        })
                    }
                    _ => None,
                })
                .unwrap_or_else(|| (placeholder.clone(), None, false, Vec::new(), true));
            let color = if is_placeholder { placeholder_color } else { color };
            // An empty field with no placeholder still draws, for the caret alone (ADR-0135
            // decision 2).
            (!content.is_empty() || caret.is_some()).then_some(Draw::Text {
                content: content.into(),
                runs,
                face: face.clone(),
                color: fade(*color, opacity),
                opacity,
                align: *align,
                centered: multiline.is_none(),
                caret,
                caret_on,
                caret_style: CaretStyle {
                    color: fade(bar.color, opacity),
                    selection: bar.selection.map(|c| fade(c, opacity)),
                    selected_text: bar.selected_text.map(|c| fade(c, opacity)),
                    ..*bar
                },
                wrap: multiline.map(|_| {
                    (crate::layout::field_rows::wrap_width(node.content_box(rect).width, bar.width), node.scrolled)
                }),
                scale,
            })
        }

        // An empty capture target draws nothing, as an empty image source does.
        PaintStyle::Capture { target, fit, live, paint_cursor, region } => {
            (!target.name().is_empty()).then(|| Draw::Capture {
                node: node_id,
                target: target.clone(),
                fit: *fit,
                alpha: opacity,
                live: *live,
                paint_cursor: *paint_cursor,
                region: *region,
            })
        }

        PaintStyle::Shader { source, progress, params, images } => (!source.is_empty()).then(|| Draw::Shader {
            source: source.into(),
            version: crate::image::FileVersion::read(source.as_ref()),
            progress: *progress,
            params: params.clone(),
            images: sampler_files(images, (node_id, ShaderRole::Node)),
            alpha: opacity,
            scale,
        }),
    }
}

/// How far a Gaussian of `sigma` spreads: the 3 sigma its kernel samples (ADR-0262).
fn reach(sigma: f32) -> f32 {
    3.0 * sigma
}

/// How far past the box `effect.shader` reads and draws, logical px.
fn shader_padding(shader: Option<&node::EffectShader>) -> f32 {
    shader.map_or(0.0, |shader| shader.padding)
}

/// `shader` as a draw carries it: the file's version, so an edit repaints, and the outline.
fn layer_shader(shader: node::EffectShader, radius: Radii, scale: f32, owner: SamplerOwner) -> LayerShader {
    LayerShader {
        version: crate::image::FileVersion::read(&shader.source),
        source: shader.source,
        params: shader.params,
        images: sampler_files(&shader.images, owner),
        progress: shader.progress,
        radius,
        scale,
    }
}

fn sampler_files(images: &[node::ShaderImage], owner: SamplerOwner) -> Vec<super::SamplerFile> {
    let version = |path: &String| crate::image::FileVersion::read(path.as_ref());
    images.iter().map(|(name, path)| (name.clone(), path.clone(), version(path), owner)).collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{effect_surface, effect_surface_src, masked, pins, resolved_surface};
    use super::*;

    use mlua::Lua;

    use crate::layout::node::MoveTween;
    use crate::layout::scene::LogicalSize;

    // display list (`build`), the seam that needs no EGL context

    /// A fractional translation lands glyph quads between pixels, where NVIDIA and Intel sample
    /// differently. Scale 1 matters: `in_buffer_pixels` returns early there.
    #[test]
    fn a_mid_slide_move_translates_by_whole_buffer_pixels_at_any_scale() {
        let src = r##"return panel { id = 'bar', width = 100, height = 20, child = rect { width = 10, height = 10, background = "#ffffff" } }"##;
        let mut tree = resolved_surface(&Lua::new(), src, LogicalSize { width: 100.0, height: 20.0 });
        tree.children[0].movement = Some(Box::new(MoveTween::test((-19.4991, 7.5008))));
        for (scale, expected) in [(1.0, [-19.0, 8.0]), (1.25, [-24.0, 9.0])] {
            let list = build(&tree, scale, None);
            let Some(Draw::Transformed { matrix, .. }) =
                list.commands.iter().map(|cmd| &cmd.draw).find(|draw| matches!(draw, Draw::Transformed { .. }))
            else {
                panic!("moving subtree at scale {scale}");
            };
            assert_eq!(matrix[4..], expected, "scale {scale}");
        }
    }

    #[test]
    fn a_node_alone_paints_its_whole_box_at_the_origin_without_its_transform_or_move() {
        let node = |transform: &str| {
            let src = format!(
                r##"return panel {{ id = 'bar', width = 100, height = 20, child =
                    rect {{ width = 10, height = 10, background = "#ffffff", {transform} }} }}"##
            );
            resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 20.0 }).children.remove(0)
        };
        let plain = build(&node("").alone(), 1.0, None);
        let mut moved = node("margin = { left = 5, top = 3 }, scale = 2, rotate = 30, translate = { x = 40, y = 9 }");
        moved.movement = Some(Box::new(MoveTween::test((-19.0, 7.0))));
        assert_eq!(build(&moved.alone(), 1.0, None), plain);
    }

    #[test]
    fn a_move_paints_into_a_parent_from_outside_the_final_layout_clip() {
        for (child, offset, blurred) in [
            (r##"rect { width = 10, height = 10, margin = { left = 100 }, background = "#ffffff" }"##, -20.0, false),
            (
                r##"rect { width = 10, height = 10, margin = { left = 150 }, background = "#ffffff", effect = { blur = 4 } }"##,
                -150.0,
                true,
            ),
            (
                r##"rect { width = 10, height = 10, margin = { left = 150 },
                children = { rect { width = 10, height = 10, background = "#ffffff", effect = { blur = 4 } } } }"##,
                -150.0,
                true,
            ),
        ] {
            let src = format!("return panel {{ id = 'bar', width = 100, height = 20, child = {child} }}");
            let mut tree = resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 20.0 });
            let before = build(&tree, 1.0, None);
            tree.children[0].movement = Some(Box::new(MoveTween::test((offset, 0.0))));
            let list = build(&tree, 1.0, None);
            let moved =
                list.commands.iter().find(|cmd| matches!(cmd.draw, Draw::Transformed { .. })).expect("moving subtree");
            let Draw::Transformed { commands, .. } = &moved.draw else { unreachable!() };
            if blurred {
                let layer = commands.iter().find(|cmd| matches!(cmd.draw, Draw::Layer { .. })).expect("blurred layer");
                assert!(!layer.clip.is_empty(), "blurred content remains in the moved surface: {src}");
            } else {
                assert!(commands.iter().any(|cmd| matches!(cmd.draw, Draw::Box { .. })), "the box paints at x=80..90");
                assert!(list.damage_since(&before, true, &[]).iter().any(|rect| rect.x0 <= 80 && rect.x1 >= 90));
            }
        }
    }

    fn image_draw(tree: &ResolvedNode) -> Option<(Option<String>, Option<f32>)> {
        build(tree, 1.0, None).commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Image { retained, dissolve, .. } => Some((retained.clone(), *dissolve)),
            _ => None,
        })
    }

    /// ADR-0183. The frame that first has the incoming texture must already be drawing the cross,
    /// or it shows the incoming at full alpha for one frame and the cross then starts by jumping
    /// back to the outgoing. Readiness is only knowable by asking for the draw, so the ask happens
    /// at zero.
    #[test]
    fn a_transition_waiting_on_its_incoming_texture_draws_it_at_zero_rather_than_at_full_alpha() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = image { id = "wp", source = "/tmp/new.png", async = true,
                transition = { duration = 400, easing = "linear" },
                width = "fill", height = "fill" } }"##;
        let mut tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });

        // Holding the old picture, the new one not yet drawn: no dissolve has started, because
        // nothing has proved the texture exists.
        tree.children[0].displayed_source = Some("/tmp/old.png".to_string());
        assert_eq!(
            image_draw(&tree),
            Some((Some("/tmp/old.png".to_string()), Some(0.0))),
            "the incoming is asked for at zero, so the frame that first has it still shows the outgoing"
        );
    }

    /// ADR-0181. Mid-dissolve the list carries the outgoing picture and the alpha the incoming is
    /// drawn over it at, in the same field the gap cover uses: the node is never doing both.
    #[test]
    fn a_dissolving_image_carries_the_outgoing_picture_and_the_alpha_to_draw_the_incoming_at() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = image { id = "wp", source = "/tmp/new.png", async = true,
                transition = { duration = 400, easing = "linear" },
                width = "fill", height = "fill" } }"##;
        let mut tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        assert_eq!(image_draw(&tree), Some((None, None)), "nothing has landed, so nothing is crossing");

        // What `note_landed_images` leaves behind: the source moved on, the outgoing on the run.
        tree.children[0].displayed_source = Some("/tmp/new.png".to_string());
        tree.children[0].dissolve = Some(Box::new(node::Dissolve {
            from: "/tmp/old.png".to_string(),
            to: "/tmp/new.png".to_string(),
            started: std::time::Instant::now(),
            spec: node::TransitionSpec {
                duration: std::time::Duration::from_millis(400),
                easing: Default::default(),
                shader: None,
                params: Vec::new(),
                images: Vec::new(),
            },
            progress: 0.25,
        }));
        assert_eq!(image_draw(&tree), Some((Some("/tmp/old.png".to_string()), Some(0.25))));

        // Both are drawn, so both are pinned; losing the outgoing mid-cross is a hole in the frame.
        let pinned = pins(&build(&tree, 1.0, None));
        assert_eq!(
            pinned,
            vec![
                (std::path::PathBuf::from("/tmp/new.png"), (200, 40)),
                (std::path::PathBuf::from("/tmp/old.png"), (200, 40)),
            ]
        );
    }

    /// ADR-0180. The cover only reaches the list while the node is behind its own source, it is
    /// pinned so `trim` cannot free the texture it is covering with, and `retain` is what turns it
    /// on: without the property the same stale `displayed_source` says nothing.
    #[test]
    fn a_retaining_image_carries_the_source_it_still_shows_until_the_named_one_catches_up() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = image { id = "wp", source = "/tmp/new.png", async = true, retain = true,
                width = "fill", height = "fill" } }"##;
        let mut tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });

        // Nothing has landed yet, so there is nothing to cover the gap with.
        assert_eq!(image_draw(&tree), Some((None, None)), "an image that never drew has no cover");

        tree.children[0].displayed_source = Some("/tmp/old.png".to_string());
        // `retain` with no transition keeps the plain cover: it has no cross to open on.
        assert_eq!(image_draw(&tree), Some((Some("/tmp/old.png".to_string()), None)));
        let list = build(&tree, 1.0, None);
        let pinned = pins(&list);
        assert_eq!(
            pinned,
            vec![
                (std::path::PathBuf::from("/tmp/new.png"), (200, 40)),
                (std::path::PathBuf::from("/tmp/old.png"), (200, 40)),
            ],
            "both are pinned on the box they are drawn at, or the cover is evicted mid-cover"
        );
        assert!(list.draws_any_of(&[std::path::PathBuf::from("/tmp/old.png")]));

        // Caught up: the pair is equal, so the list settles instead of carrying a second copy.
        tree.children[0].displayed_source = Some("/tmp/new.png".to_string());
        assert_eq!(image_draw(&tree), Some((None, None)));

        // The same stale state without the property draws nothing while the source decodes.
        let plain = r##"return panel { id = "bar", width = 200, height = 40,
            child = image { id = "wp", source = "/tmp/new.png", async = true,
                width = "fill", height = "fill" } }"##;
        let mut tree = resolved_surface(&lua, plain, LogicalSize { width: 200.0, height: 40.0 });
        tree.children[0].displayed_source = Some("/tmp/old.png".to_string());
        assert_eq!(image_draw(&tree), Some((None, None)), "`retain` is what carries the cover, not the state");
    }

    /// Each of these is in the list, so changing it repaints: ADR-0063 skips a repaint when the new
    /// list equals the last one, and a change the list does not carry would never be drawn.
    #[test]
    fn changing_only_one_property_changes_the_display_list() {
        let wide = LogicalSize { width: 200.0, height: 40.0 };
        let small = LogicalSize { width: 96.0, height: 48.0 };
        let align = |align: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 200, height = 40,
                    child = text {{ content = "hi", foreground = "#ffffffff", text_align = "{align}" }} }}"##
            )
        };
        let opacity = |opacity: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 200, height = 40, opacity = {opacity},
                    child = text {{ content = "12:00", foreground = "#ffffffff" }} }}"##
            )
        };
        let content = |content: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 200, height = 40,
                child = text {{ content = "{content}", foreground = "#ffffffff" }} }}"##
            )
        };
        let clip = |clip: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 96, height = 48, child = rect {{
                    width = 80, height = 32, radius = 16, clip = "{clip}",
                    children = {{ rect {{ width = 30, height = "fill", background = "#0000FFFF" }} }},
                }} }}"##
            )
        };
        for (what, size, a, b) in [
            ("text alignment", wide, align("start"), align("center")),
            (
                "opacity: the alpha is in the list, not applied on the way to the canvas",
                wide,
                opacity("1.0"),
                opacity("0.4"),
            ),
            // A changed string has to change the list, or the surface keeps showing a stale clock forever.
            ("text content: a new seconds digit must reach the list", wide, content("12:00:00"), content("12:00:01")),
            ("clip", small, clip("box"), clip("rounded")),
        ] {
            let a = build(&resolved_surface(&Lua::new(), &a, size), 1.0, None);
            let b = build(&resolved_surface(&Lua::new(), &b, size), 1.0, None);
            assert_ne!(a, b, "{what}");
        }
    }

    fn box_alpha(cmd: &DrawCmd) -> f32 {
        match &cmd.draw {
            Draw::Box { background, .. } if let [Fill::Color(color)] = background.as_slice() => color.a,
            other => panic!("expected a filled box, got {other:?}"),
        }
    }

    /// One `opacity` on a container fades everything under it, multiplied down the chain rather than
    /// replaced, so nothing inside a faded panel can come back solid.
    #[test]
    fn opacity_multiplies_down_the_tree() {
        let lua = Lua::new();
        for (child_opacity, expected) in [("", 0.5), ("opacity = 0.5,", 0.25)] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 200, height = 40, opacity = 0.5,
                child = rect {{ width = 100, height = 20, {child_opacity} background = "#ffffffff" }} }}"##
            );
            let tree = resolved_surface(&lua, &src, LogicalSize { width: 200.0, height: 40.0 });
            let list = build(&tree, 1.0, None);
            assert_eq!(box_alpha(&list.commands[1]), expected, "child opacity {child_opacity:?}");
        }
    }

    /// Blitted draws carry the alpha separately, because `Paint::image` takes it as an argument
    /// where a fill can bake it into the colour.
    #[test]
    fn an_icon_carries_the_faded_alpha_rather_than_a_tinted_colour() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40, opacity = 0.25,
            child = icon { name = "network-wireless", size = 16 } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let list = build(&tree, 1.0, None);
        let icon = list.commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Icon { alpha, .. } => Some(*alpha),
            _ => None,
        });
        assert_eq!(icon, Some(0.25));
    }

    /// Every border edge fades, and an edge with no colour stays absent rather than becoming a
    /// transparent one.
    #[test]
    fn a_border_fades_edge_by_edge_and_an_absent_edge_stays_absent() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40, opacity = 0.5,
            border_color = { top = "#ff0000ff" }, border_width = { top = 2 } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let list = build(&tree, 1.0, None);
        let Draw::Box { border: BorderPaint::Edges(colors), .. } = &list.commands[0].draw else {
            panic!("expected a box with edge colours");
        };
        assert_eq!(colors.top.unwrap().a, 0.5);
        assert!(colors.bottom.is_none(), "an edge the config never coloured is not faded into existence");
    }

    /// `visible = false` collapses the node and everything under it, the same rule the tree walk
    /// this replaced applied, so an invisible subtree costs nothing to compare, not just
    /// nothing to draw.
    #[test]
    fn an_invisible_node_and_its_children_contribute_nothing() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40, background = "#112233ff",
            child = rect { visible = false, background = "#ff0000ff", width = 50, height = 20,
                   children = { text { content = "hidden", foreground = "#ffffffff" } } } }"##;
        let list = build(&resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 }), 1.0, None);
        assert!(
            !list.commands.iter().any(|c| matches!(&c.draw, Draw::Text { content, .. } if &**content == "hidden")),
            "an invisible node's child reached the list: {list:?}"
        );
    }

    /// Ink passes a tight `line_height` and the last advance (#169): the clip reaches past the box
    /// within ancestors' clips, and only vertically for text wider than its box.
    #[test]
    fn a_texts_clip_reaches_past_its_box_unless_the_text_overflows_it() {
        let src = |clip: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 100, height = 60, padding = 20, clip = "{clip}",
                    child = text {{ content = "Hg", width = 40, font_size = 20, line_height = 0.5 }} }}"##
            )
        };
        let list =
            build(&resolved_surface(&Lua::new(), &src("none"), LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
        let text = list.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
        assert_eq!((text.rect.y, text.rect.height), (20.0, 10.0));
        assert!(text.clip.x0 <= 0 && text.clip.x1 >= 80, "the ink either side of the box: {:?}", text.clip);
        assert!(text.clip.y0 <= 0 && text.clip.y1 >= 40, "the ink above and below the box: {:?}", text.clip);
        let changed = |content: &str| {
            let src = src("none").replace("Hg", content);
            build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 60.0 }), 1.0, None)
        };
        // `wrap` breaks inside a word, so only a glyph wider than the box overflows it.
        for (long, x1) in [
            (r#"Hgggggggg", width = 40"#, 60),
            (r#"WW", width = 8, wrap = "word""#, 28),
            (r#"Hg", width = 10, padding = { left = 5, right = 5 }"#, 30),
            // An ellipsis alone is wider than this box.
            (r#"Hg", width = 3, elide = "end""#, 23),
        ] {
            let src = src("none").replace(r#"Hg", width = 40"#, long);
            let list =
                build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
            let text = list.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
            assert_eq!((text.clip.x0, text.clip.x1), (20, x1), "width bounds overflow: {long}");
        }
        // A content-sized box is exactly its advances wide, and that text fits it.
        // So is a capped wrap whose wider line was dropped.
        for fits in [
            r#"field", font_size = 23"#,
            r#"Wf.;", font_size = 17.3"#,
            r#"field", font_size = 23, wrap = "word""#,
            r#"i W", width = 8, wrap = "word", max_lines = 1, font_size = 20"#,
        ] {
            let src = src("none").replace(r#"Hg", width = 40, font_size = 20"#, fits);
            let list =
                build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
            let text = list.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
            let right = (text.rect.x + text.rect.width) as i32;
            assert!(
                text.clip.x0 < 20 && text.clip.x1 > right + 10,
                "ink room past the advances: {fits} {:?}",
                text.clip
            );
        }
        // An empty box draws nothing, whatever room its ink would have.
        for empty in [r#"Hg", width = 40, height = 0"#, r#"Hg", width = 0"#] {
            let src = src("none").replace(r#"Hg", width = 40"#, empty);
            let list =
                build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
            assert!(!list.commands.iter().any(|c| matches!(c.draw, Draw::Text { .. })), "{empty}");
        }
        // A box outside a clipping ancestor still draws the ink reaching back in.
        let row = r##"return panel { id = "bar", width = 100, height = 60, padding = 20,
            child = column { width = 40, clip = "box", children = {
                text { content = "f", width = 10, font_size = 20, margin = { left = 40 } } } } }"##;
        let culled = build(&resolved_surface(&Lua::new(), row, LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
        let text = culled.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).expect("the ink in the column");
        assert_eq!((text.clip.x0, text.clip.x1, text.rect.x), (40, 60, 60.0));
        let damage = changed("Hy").damage_since(&list, true, &[]);
        assert!(damage.iter().any(|r| r.y1 >= 40 && r.y0 <= 0), "damage covers the ink: {damage:?}");
        let boxed =
            build(&resolved_surface(&Lua::new(), &src("box"), LogicalSize { width: 100.0, height: 60.0 }), 1.0, None);
        let text = boxed.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
        assert!(text.clip.y0 >= 0 && text.clip.y1 <= 60, "a clipping ancestor still cuts the ink: {:?}", text.clip);
    }

    /// `padding` grows a `text` or `textfield` box, and the glyphs lay out inside it, not at its corner.
    #[test]
    fn text_draws_inside_its_padding() {
        // A `text` that fits its box keeps one em of ink room around it; a field's scrolled line stops at it.
        for (child, clip) in [
            (r#"text { content = "Hg", width = 40, font_size = 20, line_height = 0.5,"#, (0, 160)),
            (
                r#"textfield { placeholder = "Hg", width = 40, height = 20, font_size = 20, line_height = 0.5,"#,
                (40, 120),
            ),
        ] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 100, height = 60, padding = 20,
                    child = {child} padding = {{ top = 8, left = 6, right = 4, bottom = 2 }} }} }}"##
            );
            let tree = resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 60.0 });
            let list = build(&tree, 2.0, None);
            let text = list.commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
            assert_eq!(text.rect, LogicalRect { x: 52.0, y: 56.0, width: 60.0, height: 20.0 }, "{child}");
            // Both keep one em of room above the tight line box at y = 40.
            assert_eq!((text.clip.x0, text.clip.x1, text.clip.y0), (clip.0, clip.1, 0), "{child}");
        }
    }

    // textfield masking

    fn lock_target() -> node::SecureSubmitTarget {
        node::SecureSubmitTarget { action: shared::SecureAction::LockAuthenticate, name: None }
    }

    /// `count` characters typed under the mask of the field `id`.
    fn typed(id: NodeId, target: &node::SecureSubmitTarget, count: usize) -> FieldFocus<'_> {
        FieldFocus::Masked { id, target, filled: count, slots: &[], revealed: None }
    }

    /// One surface holding a password field.
    fn password_surface(lua: &Lua) -> ResolvedNode {
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, placeholder = "password",
                mask_character = "*",
                secure_submit = { capability = "lock", action = "authenticate" } } }"##;
        resolved_surface(lua, src, LogicalSize { width: 200.0, height: 40.0 })
    }

    fn drawn_text(list: &DisplayList) -> Vec<String> {
        list.commands
            .iter()
            .filter_map(|c| match &c.draw {
                Draw::Text { content, .. } => Some(content.to_string()),
                _ => None,
            })
            .collect()
    }

    fn reply_surface(lua: &Lua) -> ResolvedNode {
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, placeholder = "Reply",
                on_submit = function(text) end } }"##;
        resolved_surface(lua, src, LogicalSize { width: 200.0, height: 40.0 })
    }

    #[test]
    fn keyboard_focus_draws_an_outline_for_the_selected_node() {
        let lua = Lua::new();
        let tree = reply_surface(&lua);
        let id = tree.children[0].id;
        let idle = build_with_control(&tree, 1.0, &[], None, &test_shaping());
        let focused = build_with_control(&tree, 1.0, &[], Some(id), &test_shaping());
        assert_eq!(focused.commands.len(), idle.commands.len() + 2);
        assert!(focused.commands.iter().rev().take(2).all(|cmd| matches!(cmd.draw, Draw::Box { .. })));

        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, placeholder = "Reply", focus_ring = false,
                on_submit = function(text) end } }"##;
        let ringless = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let id = ringless.children[0].id;
        assert_eq!(
            build_with_control(&ringless, 1.0, &[], Some(id), &test_shaping()).commands.len(),
            idle.commands.len()
        );
    }

    /// `ring` strokes `width` px at `offset` px from the edge: each rounded corner grows with it, a
    /// square one stays square, and its clip reaches out past the node's own `clip = "box"`.
    #[test]
    fn a_ring_sits_offset_px_outside_or_inside_the_box() {
        for (offset, rect, corner, clip) in [
            (2, (35.0, 35.0, 50.0, 30.0), 11.0, PhysicalRect { x0: 35, y0: 35, x1: 85, y1: 65 }),
            (-4, (41.0, 41.0, 38.0, 18.0), 5.0, PhysicalRect { x0: 40, y0: 40, x1: 80, y1: 60 }),
        ] {
            let list = effect_surface(&format!(
                r##"rect {{ width = 40, height = 20, clip = "box", radius = {{ top_left = 6 }},
                    ring = {{ width = 3, color = "#89b4ff", offset = {offset} }} }}"##
            ));
            let ring = list.commands.last().unwrap();
            let Draw::Box { background, radius, border, widths, .. } = &ring.draw else {
                panic!("a box: {:?}", ring.draw)
            };
            assert!(background.is_empty(), "a gap, not a fill");
            assert_eq!(radius, &Radii([corner, 0.0, 0.0, 0.0], 0.0, None));
            assert_eq!(*widths, EdgeInsets { top: 3.0, right: 3.0, bottom: 3.0, left: 3.0 });
            assert!(matches!(border, BorderPaint::Edges(c) if c.top.is_some() && c.left == c.top));
            let (x, y, width, height) = rect;
            assert_eq!(ring.rect, LogicalRect { x, y, width, height });
            assert_eq!(ring.clip, clip, "the node's own clip does not cut it");
        }
        // No width, no colour, or an inner edge inverted by an inset past the box: nothing.
        let plain = effect_surface("rect { width = 40, height = 20 }").commands.len();
        for ring in [
            r##"{ width = 0, color = "#89b4ff", offset = 2 }"##,
            r##"{ width = 3, color = "#89b4ff00" }"##,
            r##"{ width = 3, color = "#89b4ff", offset = -12 }"##,
        ] {
            let list = effect_surface(&format!("rect {{ width = 40, height = 20, ring = {ring} }}"));
            assert_eq!(list.commands.len(), plain, "{ring}");
        }
    }

    /// On a `shape` the ring strokes the contour moved out by the offset plus half its width,
    /// inward for a negative offset; like any path it stays logical for the canvas to scale.
    #[test]
    fn a_ring_follows_a_shape() {
        for (scale, offset) in [(1.0_f32, 2.0_f32), (2.0, -4.0)] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 200, height = 100, padding = 40, child = rect {{ width = 40,
                    height = 20, shape = {}, ring = {{ width = 3, color = "#89b4ff", offset = {offset} }} }} }}"##,
                node::shape::TAIL
            );
            let tree = resolved_surface(&Lua::new(), &src, LogicalSize { width: 200.0, height: 100.0 });
            let list = build(&tree, scale, None);
            let Draw::Path(path, _) = &list.commands.last().unwrap().draw else { panic!("a path") };
            assert_eq!((path.stroke_width, path.stroke_join), (3.0, node::StrokeJoin::Round));
            let left = path.commands.points.iter().step_by(2).copied().fold(f32::MAX, f32::min);
            let want = -(offset + 1.5);
            assert!((left - want).abs() < 0.1, "the left edge's centre line is at {want}, got {left}");
        }
    }

    /// The plain half of `textfield` (ADR-0092). Unfocused it is a placeholder like any other
    /// field; focused it shows what has been typed, with a caret after it. An empty focused field
    /// shows its placeholder, the same as an empty idle one and an empty masked one (ADR-0135):
    /// a field that holds the keyboard from its first frame has no idle state to be confused with.
    /// Focus names one node, so a focus naming another leaves this field alone.
    #[test]
    fn a_plain_textfield_shows_its_placeholder_until_its_own_focus_holds_text() {
        let lua = Lua::new();
        let tree = reply_surface(&lua);
        let id = tree.children[0].id;
        let plain =
            |id, text: &'static str, at| FieldFocus::Plain { id, text, caret: Some((at, at, false)), caret_on: true };
        for (what, focus, drawn) in [
            ("unfocused", None, "Reply"),
            ("focused but empty", Some(plain(id, "", 0)), "Reply"),
            ("another node focused", Some(plain(NodeId::test(9999), "not mine", 0)), "Reply"),
            ("typed", Some(plain(id, "on my way", 9)), "on my way"),
        ] {
            assert_eq!(drawn_text(&build(&tree, 1.0, focus.as_ref())), vec![drawn.to_string()], "{what}");
        }
    }

    #[test]
    fn the_placeholder_and_caret_take_their_own_colors_and_typed_text_takes_foreground() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, placeholder = "Reply", foreground = "#ff0000",
                placeholder_color = "#00ff00", caret = { color = "#0000ff" }, on_submit = function(text) end } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let color = |list: &DisplayList| {
            list.commands.iter().find_map(|cmd| match &cmd.draw {
                Draw::Text { color, .. } => Some((color.r, color.g)),
                _ => None,
            })
        };
        assert_eq!(color(&build(&tree, 1.0, None)), Some((0.0, 1.0)));
        let id = tree.children[0].id;
        let typed =
            build(&tree, 1.0, Some(&FieldFocus::Plain { id, text: "x", caret: Some((1, 1, false)), caret_on: true }));
        assert_eq!(color(&typed), Some((1.0, 0.0)));
        let caret = typed.commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Text { caret_style, .. } => Some((caret_style.color.r, caret_style.color.b)),
            _ => None,
        });
        assert_eq!(caret, Some((0.0, 1.0)));
    }

    #[test]
    fn an_unfocused_field_draws_its_parked_draft() {
        let lua = Lua::new();
        let tree = reply_surface(&lua);
        let id = tree.children[0].id;
        let draft = FieldFocus::Plain { id, text: "half a sentence", caret: None, caret_on: false };
        let list = build_with_control(&tree, 1.0, std::slice::from_ref(&draft), None, &test_shaping());
        assert_eq!(drawn_text(&list), vec!["half a sentence".to_string()]);
        // A password being typed elsewhere in the form must not hide it.
        let target = lock_target();
        let typing = typed(NodeId::test(999), &target, 4);
        assert_eq!(
            drawn_text(&build_with_control(&tree, 1.0, &[typing, draft], None, &test_shaping())),
            vec!["half a sentence"]
        );
    }

    #[test]
    fn preedit_is_visible_and_underlined() {
        let lua = Lua::new();
        let tree = reply_surface(&lua);
        let id = tree.children[0].id;
        let list = build(
            &tree,
            1.0,
            Some(&FieldFocus::Composing {
                id,
                text: "ab",
                selection: (1, 1),
                preedit: "語",
                cursor: (3, 3),
                caret_on: true,
            }),
        );
        let (content, runs, caret) = list
            .commands
            .iter()
            .find_map(|cmd| match &cmd.draw {
                Draw::Text { content, runs, caret, .. } => Some((content, runs, caret)),
                _ => None,
            })
            .unwrap();
        assert_eq!(content.as_ref(), "a語b");
        assert_eq!(*caret, Some((4, 4, false)));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].range, 1..4);
        assert!(runs[0].underline);

        let hidden = build(
            &tree,
            1.0,
            Some(&FieldFocus::Composing {
                id,
                text: "ab",
                selection: (1, 1),
                preedit: "語",
                cursor: (-1, -1),
                caret_on: true,
            }),
        );
        assert!(
            hidden
                .commands
                .iter()
                .any(|cmd| { matches!(&cmd.draw, Draw::Text { caret: Some((4, 4, false)), caret_on: false, .. }) })
        );
    }

    /// A masked field draws the placeholder unless the focus is a masked one addressed to it: a
    /// plain focus's text, no focus, an empty count and another node's or capability's count never reach the list.
    #[test]
    fn a_password_field_draws_its_placeholder_unless_it_is_the_masked_focus() {
        let lua = Lua::new();
        let tree = password_surface(&lua);
        let id = tree.children[0].id;
        let target = lock_target();
        let slotted = slots_surface(&Lua::new());
        assert_eq!(slotted.children[0].id, id);
        let dark = build(&slotted, 1.0, None);
        assert_ne!(build(&slotted, 1.0, Some(&typed(id, &target, 9))), dark, "the tenth slot's cursor");
        // Focus is a `{ capability, action }` pair, so a field addressed somewhere else must not
        // fill just because some other field is focused on the same surface. This is the same
        // routing rule `input::keyboard::retarget_secure_submit` enforces for the bytes themselves.
        let elsewhere = node::SecureSubmitTarget { action: shared::SecureAction::NetworkConnect, name: None };
        for (what, focus) in [
            (
                "a plain focus",
                Some(FieldFocus::Plain { id, text: "hunter2", caret: Some((0, 0, false)), caret_on: true }),
            ),
            ("no focus", None),
            ("an empty count", Some(typed(id, &target, 0))),
            ("another node", Some(typed(NodeId::test(999), &target, 9))),
            // A PSK's length must not leak onto the lock screen's field.
            ("another capability", Some(typed(id, &elsewhere, 9))),
        ] {
            assert_eq!(drawn_text(&build(&tree, 1.0, focus.as_ref())), vec!["password".to_string()], "{what}");
            // With slots an empty count shows the first one's cursor.
            if what != "an empty count" {
                assert_eq!(build(&slotted, 1.0, focus.as_ref()), dark, "{what}");
            }
        }
    }

    /// Focus carries polkit's request id; the scene declares the field without one. With no
    /// `mask_character` the dots default to a bullet.
    #[test]
    fn a_polkit_field_draws_the_mask_for_a_focus_stamped_with_its_request() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28,
                secure_submit = { capability = "polkit", action = "authenticate" } } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let target =
            node::SecureSubmitTarget { action: shared::SecureAction::PolkitAuthenticate, name: Some("1".to_string()) };
        let focus = typed(tree.children[0].id, &target, 3);
        assert_eq!(drawn_text(&build(&tree, 1.0, Some(&focus))), vec!["•••".to_string()]);
    }

    /// `masked = false` draws the text, but only when the node itself says so: a revealed focus on a
    /// masked node still draws the mask.
    #[test]
    fn an_unmasked_secure_field_draws_its_text_and_a_masked_one_never_does() {
        let lua = Lua::new();
        let target = lock_target();
        let focus = |tree: &ResolvedNode| FieldFocus::Masked {
            id: tree.children[0].id,
            target: &target,
            filled: 6,
            slots: &[],
            revealed: Some("123456"),
        };
        let masked = password_surface(&lua);
        // Only the mask reaches a list, which is cloned and retained where ADR-0005 keeps a secret out.
        let list = build(&masked, 1.0, Some(&focus(&masked)));
        assert_eq!(drawn_text(&list), vec!["******".to_string()]);
        // Typing changes the list, or `paint_surface` skips the repaint and the dots never appear.
        let five = typed(masked.children[0].id, &target, 5);
        let five = build(&masked, 1.0, Some(&five));
        assert_eq!(drawn_text(&five), vec!["*****".to_string()], "nothing revealed draws only the mask");
        assert_ne!(list, five);
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, masked = false,
                secure_submit = { capability = "lock", action = "authenticate" } } }"##;
        let shown = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let list = build(&shown, 1.0, Some(&focus(&shown)));
        assert_eq!(drawn_text(&list), vec!["123456".to_string()]);
        let scroll = list.commands.iter().find_map(|c| match c.draw {
            Draw::Text { caret, caret_on, .. } => Some((caret, caret_on)),
            _ => None,
        });
        assert_eq!(scroll, Some((Some((6, 6, false)), false)), "a long answer scrolls to its end, with no bar drawn");
    }

    /// The dots are shaped in the field's own typeface, and no caret position is ever derived from them.
    #[test]
    fn a_masked_fields_dots_carry_its_typeface_and_no_caret() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = textfield { width = "fill", height = 28, font_size = 20, letter_spacing = 3,
                secure_submit = { capability = "lock", action = "authenticate" } } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let target = lock_target();
        let list = build(&tree, 1.0, Some(&typed(tree.children[0].id, &target, 3)));
        let Some(Draw::Text { face, caret, .. }) =
            list.commands.iter().map(|cmd| &cmd.draw).find(|d| matches!(d, Draw::Text { .. }))
        else {
            panic!("the dots are drawn: {list:?}")
        };
        assert_eq!((face.font_size, face.letter_spacing, *caret), (20.0, 3.0, None));
        let point = crate::geometry::LogicalPoint { x: 5.0, y: 5.0 };
        let shaping = crate::text::shaping::ShapingHandle::spawn();
        assert_eq!(crate::layout::hit::caret_at(&[&tree, &tree.children[0]], point, "", 0, &shaping), None);
    }

    /// ADR-0336. A node with `effect.shader` is one layer carrying the program, and the repaint it
    /// causes reaches every input: `padding` grows its clip, and a `params` change or a saved file
    /// changes the command, which is what keeps `TextPainter` from compositing the old layer.
    #[test]
    fn an_effect_shader_layer_carries_its_padding_params_and_file_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.frag");
        std::fs::write(&path, "void main() {}").unwrap();
        let src = |padding: u32, k: u32| {
            format!(
                r##"return panel {{ id = "bar", width = 200, height = 100, padding = 40, child = rect {{ width = 20,
                height = 20, radius = 5, background = "#ffffff", effect = {{ shader = {{ source = "{}",
                padding = {padding}, params = {{ k = {k} }} }} }} }} }}"##,
                path.display()
            )
        };
        let layer = |padding, k| {
            let list = effect_surface_src(&src(padding, k));
            list.commands.iter().find(|cmd| matches!(cmd.draw, Draw::Layer { .. })).expect("a layer").clone()
        };
        let plain = layer(0, 1);
        let Draw::Layer { shader: Some(shader), effect, .. } = &plain.draw else { panic!("a shader layer: {plain:?}") };
        assert_eq!(
            (shader.params.clone(), shader.radius.clone()),
            (vec![("k".to_string(), vec![1.0])], Radii::from(5.0))
        );
        assert!(effect.shader.is_none(), "the program travels in the layer's `shader` alone");
        assert!(plain.clip.x0 >= 38 && plain.clip.x1 <= 62, "the box and its outline's edge: {:?}", plain.clip);
        assert_eq!(layer(12, 1).clip, PhysicalRect { x0: 28, y0: 28, x1: 72, y1: 72 }, "padding grows the clip");
        assert_ne!(layer(0, 2), plain, "a param change is a different command");
        std::fs::write(&path, "void main() { fragColor = vec4(1.0); }").unwrap();
        assert_ne!(layer(0, 1), plain, "so is a saved file");
    }

    /// Opacity is baked into the list (ADR-0063), so a gradient fades stop by stop like a colour.
    #[test]
    fn opacity_fades_every_gradient_stop() {
        let list = masked(
            r##"rect { width = 80, height = 32, opacity = 0.5,
                background = { gradient = "radial", stops = { { 0, "#ffffff" }, { 1, "#ffffff80" } } } }"##,
        );
        let Draw::Box { background, .. } = &list.commands[1].draw else { panic!("{list:?}") };
        let [Fill::Gradient(gradient)] = background.as_slice() else { panic!("{list:?}") };
        let alphas: Vec<f32> = gradient.stops.iter().map(|(_, color)| color.a).collect();
        assert_eq!(alphas, [0.5, 0.5 * 128.0 / 255.0]);
    }

    /// Three overlapping 20px siblings, red channel 1, 2, 3, under a parent with `radius` and a
    /// rounded clip; `zs` are their `z`, bound to a signal.
    fn stacked(zs: [&str; 3], radius: f32) -> DisplayList {
        let lua = Lua::new();
        let sibling = |n: i32| {
            format!(
                r##"rect {{ width = 20, height = 20, background = "#0{n}0000", z = state("z{n}", {}) }}"##,
                zs[n as usize - 1]
            )
        };
        let src = format!(
            r##"return panel {{ id = "bar", width = 200, height = 40, child = row {{ spacing = -10, radius = {radius},
                clip = "rounded", children = {{ {}, {}, {} }} }} }}"##,
            sibling(1),
            sibling(2),
            sibling(3)
        );
        build(&resolved_surface(&lua, &src, LogicalSize { width: 200.0, height: 40.0 }), 1.0, None)
    }

    /// The red channels of every box fill in paint order, into groups.
    fn fill_order(commands: &[DrawCmd]) -> Vec<u8> {
        commands
            .iter()
            .flat_map(|c| match &c.draw {
                Draw::Box { background, .. } if let [Fill::Color(color)] = background.as_slice() => {
                    vec![(color.r * 255.0).round() as u8]
                }
                draw => draw.nested().map_or_else(Vec::new, fill_order),
            })
            .collect()
    }

    /// ADR-0259: ascending `z`, declaration order among equals, inside a rounded clip too.
    #[test]
    fn siblings_paint_in_ascending_z_and_declaration_order_among_equals() {
        for radius in [0.0, 6.0] {
            let order = |zs| fill_order(&stacked(zs, radius).commands);
            assert_eq!(order(["0", "0", "0"]), [1, 2, 3], "radius {radius}");
            assert_eq!(order(["1", "0", "0"]), [2, 3, 1], "radius {radius}");
            assert_eq!(order(["0", "0", "-1"]), [3, 1, 2], "radius {radius}");
            assert_eq!(order(["1", "0", "-0.0"]), [2, 3, 1], "-0.0 equals 0, radius {radius}");
        }
    }

    /// ADR-0254. An opaque box's silhouette is its own shape, so its shadow is one gradient quad
    /// drawn first, faded with the node, and clipped to its offset, spread and blurred extent
    /// rather than to the box.
    #[test]
    fn an_opaque_box_casts_its_shadow_as_one_gradient_under_its_fill() {
        let card = |rest: &str| {
            effect_surface(&format!(
                r##"rect {{ width = 40, height = 20, radius = 6, background = "#ffffff", {rest}
                    shadows = {{ {{ color = "#00000080", blur = 8, offset = {{ y = 4 }}, spread = 2 }} }}}}"##
            ))
        };
        let list = card("opacity = 0.5,");
        let at = list.commands.iter().position(|cmd| matches!(cmd.draw, Draw::Shadow { .. })).expect("a shadow");
        let Draw::Shadow { shadow, radius, knockout } = list.commands[at].draw.clone() else { unreachable!() };
        assert_eq!((radius, knockout), (Radii::from(6.0), true), "a fading card shows no shadow through its body");
        assert!((shadow.color.a - 0.5 * 128.0 / 255.0).abs() < 1e-6, "faded with the node: {shadow:?}");
        assert!(matches!(list.commands[at + 1].draw, Draw::Box { .. }), "the fill covers the shadow");
        // The box is 40..80 x 40..60; the shadow's box is 38..82 x 42..66, blurred 3 sigma, 12, further out.
        assert_eq!(list.commands[at].clip, PhysicalRect { x0: 26, y0: 30, x1: 94, y1: 78 });
        assert!(!list.commands.iter().any(|cmd| matches!(cmd.draw, Draw::Layer { .. })), "no offscreen");
        let opaque = card("");
        assert!(opaque.commands.iter().any(|cmd| matches!(cmd.draw, Draw::Shadow { knockout: false, .. })));
        assert_eq!(card(r#"shadow_mode = "content","#), opaque, "the same in either mode (ADR-0260)");
    }

    /// ADR-0254. Anything but an opaque box casts the shadow of its pixels, so its subtree goes
    /// offscreen as one group. Its content already carries the opacity, so the shadow colour
    /// does not fade twice.
    #[test]
    fn text_or_a_translucent_box_casts_its_shadow_through_one_offscreen_layer() {
        for child in [
            r##"text { content = "hi", opacity = 0.5, shadows = { { blur = 4, offset = { x = 3 } } } }"##,
            r##"rect { width = 40, height = 20, background = "#ffffff80", opacity = 0.5,
                shadows = { { blur = 4, offset = { x = 3 } } }, shadow_mode = "content", children = { text { content = "hi" } } }"##,
        ] {
            let list = effect_surface(child);
            let layer = list.commands.last().unwrap();
            let Draw::Layer { effect, commands, alpha, .. } = &layer.draw else {
                panic!("{child}: expected a layer, got {:?}", layer.draw)
            };
            let (shadows, blur) = (&effect.shadows, &effect.blur);
            let [shadow] = shadows.as_slice() else { panic!("{child}: one shadow, got {shadows:?}") };
            assert_eq!((shadow.color.a, *blur, *alpha), (1.0, 0.0, 1.0), "{child}");
            // The blur reaches 3 sigma, 6px, around the box, and the offset shifts its right edge 3.
            let node = snap_to_physical(layer.rect, 1.0);
            let text = commands.iter().find(|c| matches!(c.draw, Draw::Text { .. })).unwrap();
            let Draw::Text { face, .. } = &text.draw else { unreachable!() };
            let blurred = |ink: i32| PhysicalRect {
                x0: node.x0 - 6 - ink,
                y0: node.y0 - 6 - ink,
                x1: node.x1 + 9 + ink,
                y1: node.y1 + 6 + ink,
            };
            // A text's ink reaches one em past its box and blurs past that; a child's widens the layer to cover it.
            let expected = if child.starts_with("text") {
                blurred(face.font_size as i32)
            } else {
                blurred(0).union(command_bounds(text))
            };
            assert_eq!(layer.clip, expected, "{child}");
        }
    }

    /// ADR-0331. An inset shadow draws above every background layer and under the children; the
    /// border follows it, and the children only in the rounded clip's group. It opens no layer.
    #[test]
    fn an_inset_shadow_paints_between_the_fill_and_the_children_with_the_border_last() {
        fn kinds(commands: &[DrawCmd]) -> Vec<&'static str> {
            commands
                .iter()
                .flat_map(|cmd| match &cmd.draw {
                    Draw::Box { background, .. } if !background.is_empty() => vec!["fill"],
                    Draw::Box { .. } => vec!["border"],
                    Draw::InsetShadow { .. } => vec!["inset"],
                    Draw::Text { .. } => vec!["text"],
                    draw => draw.nested().map_or_else(Vec::new, kinds),
                })
                .collect()
        }
        for (body, want) in [
            ("", ["fill", "inset", "border", "text"]),
            (", radius = 6", ["fill", "inset", "border", "text"]),
            (r#", radius = 6, clip = "rounded""#, ["fill", "inset", "text", "border"]),
        ] {
            let list = effect_surface(&format!(
                r##"rect {{ width = 40, height = 20, background = {{ "#ff0000", "#00ff00" }}, border_width = 2,
                    border_color = "#0000ff", shadows = {{ {{ blur = 4, inset = true, offset = {{ y = 2 }} }} }}{body},
                    children = {{ text {{ content = "hi" }} }} }}"##
            ));
            let all = kinds(&list.commands);
            let from = all.iter().position(|k| *k == "fill").unwrap();
            assert_eq!(all[from..], want, "{body}");
            assert!(!list.commands.iter().any(|cmd| matches!(cmd.draw, Draw::Layer { .. } | Draw::Shadow { .. })));
        }
    }

    /// Without `clip`, a child laid out past its parent paints there, as CSS `overflow: visible`,
    /// and its change damages where it paints; a scroll viewport, a mask and the surface still cut.
    #[test]
    fn only_a_scroll_viewport_a_mask_or_the_surface_cuts_by_default() {
        fn at(commands: &[DrawCmd], y: f32) -> Option<PhysicalRect> {
            commands.iter().find_map(|cmd| match &cmd.draw {
                Draw::Box { .. } if cmd.rect.y == y => Some(cmd.clip),
                draw => draw.nested().and_then(|inner| at(inner, y)),
            })
        }
        // `effect_surface` pads by 40, so the 20px parent ends at 60 and the child starts at 64.
        let child = |color: &str| {
            format!(r##"rect {{ width = 40, height = 20, margin = {{ top = 24 }}, background = "{color}" }}"##)
        };
        let list = |parent: &str, color: &str| effect_surface(&parent.replace("CHILD", &child(color)));
        let spill = PhysicalRect { x0: 40, y0: 64, x1: 80, y1: 84 };
        for parent in [
            "rect { width = 40, height = 20, children = { CHILD } }",
            "column { width = 40, height = 20, children = { CHILD } }",
            "list { width = 40, height = 20, items = { 1 }, each = function() return CHILD end }",
        ] {
            assert_eq!(at(&list(parent, "#ffffff").commands, 64.0), Some(spill), "{parent}");
            let damage = list(parent, "#000000").damage_since(&list(parent, "#ffffff"), true, &[]);
            assert!(damage.iter().any(|d| d.intersect(spill) == spill), "{parent}: {damage:?}");
        }
        for parent in [
            r#"rect { width = 40, height = 20, clip = "box", children = { CHILD } }"#,
            r#"column { width = 40, height = 20, scroll = scroll("s"), children = { CHILD } }"#,
            r#"list { width = 40, height = 20, scroll = scroll("l"), items = { 1 }, each = function() return CHILD end }"#,
            r#"rect { width = 40, height = 20, mask = { source = "/nonexistent/mask.svg" }, children = { CHILD } }"#,
        ] {
            assert_eq!(at(&list(parent, "#ffffff").commands, 64.0), None, "{parent}");
        }
        let past_the_panel = effect_surface(
            r##"rect { width = 40, height = 20, children = { rect { width = 40, height = 20, margin = { top = 80 },
                background = "#ffffff" } } }"##,
        );
        assert_eq!(at(&past_the_panel.commands, 120.0), None, "the 100px panel cuts a child at 120");
    }

    /// #188. The effect target bound maps through every ancestor's inverse transform, so a layer
    /// under `scale`, `translate` or `rotate` is cut to the surface in surface coordinates rather
    /// than in the node's own pre-transform coordinates.
    #[test]
    fn a_layer_under_a_transformed_ancestor_cuts_to_the_surface_after_the_transform() {
        fn find_layer(commands: &[DrawCmd]) -> Option<PhysicalRect> {
            commands.iter().find_map(|cmd| match &cmd.draw {
                Draw::Layer { .. } => Some(cmd.clip),
                draw => draw.nested().and_then(find_layer),
            })
        }
        // Scaled down: a 1920x1080 subtree at scale 0.25 fills a 480x270 panel, at scale 1 and 2.
        let scaled_src = r##"return panel { id = "bar", width = 480, height = 270, child = rect {
            width = 1920, height = 1080, scale = 0.25, origin = { x = 0, y = 0 }, children = {
                rect { width = 1920, height = 1080, effect = { shader = { source = "/s.frag" } },
                    background = "#ffffff" } } } }"##;
        let tree = resolved_surface(&Lua::new(), scaled_src, LogicalSize { width: 480.0, height: 270.0 });
        assert_eq!(
            find_layer(&build(&tree, 1.0, None).commands),
            Some(PhysicalRect { x0: 0, y0: 0, x1: 1920, y1: 1080 })
        );
        assert_eq!(
            find_layer(&build(&tree, 2.0, None).commands),
            Some(PhysicalRect { x0: 0, y0: 0, x1: 3840, y1: 2160 })
        );

        // Unclipped surface under scale 0.25: an oversized child stops at the inverse-mapped surface + 3 sigma,
        // at buffer scale 1 and 2.
        let unclipped = r##"return panel { id = "bar", width = 480, height = 270, clip = "none", child = rect {
            width = 1920, height = 1080, scale = 0.25, origin = { x = 0, y = 0 }, children = {
                rect { width = 40, height = 20, effect = { blur = 2 },
                    children = { rect { width = 8000, height = 8000, margin = { left = -4000 }, background = "#ffffff" } } } } } }"##;
        let tree = resolved_surface(&Lua::new(), unclipped, LogicalSize { width: 480.0, height: 270.0 });
        assert_eq!(
            find_layer(&build(&tree, 1.0, None).commands),
            Some(PhysicalRect { x0: -6, y0: -6, x1: 1926, y1: 1086 })
        );
        assert_eq!(
            find_layer(&build(&tree, 2.0, None).commands),
            Some(PhysicalRect { x0: -12, y0: -12, x1: 3852, y1: 2172 })
        );

        // Translated into view from outside the panel's unshifted coordinates.
        let translated = r##"return panel { id = "bar", width = 200, height = 100, child = rect {
            width = 1200, height = 100, translate = { x = -1000 }, children = {
                rect { width = 100, height = 40, margin = { left = 1050 }, background = "#ffffff",
                    effect = { shader = { source = "/s.frag" } } } } } }"##;
        let list =
            build(&resolved_surface(&Lua::new(), translated, LogicalSize { width: 200.0, height: 100.0 }), 1.0, None);
        // `command_bounds` pads the child's fill by 2 px for femtovg's scissor AA.
        assert_eq!(find_layer(&list.commands), Some(PhysicalRect { x0: 1048, y0: 0, x1: 1152, y1: 42 }));

        // Rotated 90 degrees: y = 120..180 lands inside a 200x100 panel even though it is past y = 100.
        let rotated = r##"return panel { id = "bar", width = 200, height = 100, child = rect {
            width = 100, height = 200, rotate = 90, origin = { x = 0, y = 0 }, translate = { x = 200 }, children = {
                rect { width = 40, height = 60, margin = { top = 120 }, background = "#ffffff",
                    effect = { shader = { source = "/s.frag" } } } } } }"##;
        let list =
            build(&resolved_surface(&Lua::new(), rotated, LogicalSize { width: 200.0, height: 100.0 }), 1.0, None);
        assert_eq!(find_layer(&list.commands), Some(PhysicalRect { x0: 0, y0: 118, x1: 42, y1: 182 }));

        // Nested layer inside a blurred, scaled-up parent: the child sits just past the surface
        // (local x = 102..106 on a 200 px panel at scale 2), inside the parent blur's 12 px reach.
        let nested = r##"return panel { id = "bar", width = 200, height = 100, clip = "none", child = rect {
            width = 200, height = 100, scale = 2, origin = { x = 0, y = 0 }, effect = { blur = 4 }, children = {
                rect { width = 4, height = 40, margin = { left = 102 }, background = "#ff0000",
                    effect = { saturate = 2 } } } } }"##;
        let list =
            build(&resolved_surface(&Lua::new(), nested, LogicalSize { width: 200.0, height: 100.0 }), 1.0, None);
        let Draw::Transformed { commands, .. } = &list.commands.last().unwrap().draw else { panic!("transform") };
        let Draw::Layer { commands, .. } = &commands[0].draw else { panic!("outer layer") };
        assert_eq!(find_layer(commands), Some(PhysicalRect { x0: 100, y0: -2, x1: 108, y1: 42 }));
    }

    /// One conversion puts every draw's geometry in buffer pixels; text metrics stay logical.
    #[test]
    fn a_list_built_at_scale_two_doubles_every_draws_geometry() {
        let src = r##"return panel { id = "bar", width = 200, height = 100, padding = 10, child = rect {
            width = 40, height = 20, radius = 4, border_width = 1, border_color = "#ffffff",
            shadows = { { blur = 2, offset = { x = 3 }, spread = 1 } },
            children = { text { content = "a", font_size = 12 } } } }"##;
        let list = build(&resolved_surface(&Lua::new(), src, LogicalSize { width: 200.0, height: 100.0 }), 2.0, None);
        let shadow = list.commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Shadow { shadow, radius, .. } => Some((cmd.rect, *shadow, radius.clone())),
            _ => None,
        });
        let (rect, shadow, radius) = shadow.expect("a box shadow");
        assert_eq!(rect, LogicalRect { x: 20.0, y: 20.0, width: 80.0, height: 40.0 });
        assert_eq!((shadow.blur, shadow.offset, shadow.spread, radius), (4.0, (6.0, 0.0), 2.0, Radii::from(8.0)));
        let border = list.commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Box { radius, widths, .. } if widths.top > 0.0 => Some((radius.clone(), widths.top)),
            _ => None,
        });
        assert_eq!(border, Some((Radii::from(8.0), 2.0)));
        let text = list.commands.iter().find_map(|cmd| match &cmd.draw {
            Draw::Text { face, .. } => Some(face.font_size),
            _ => None,
        });
        assert_eq!(text, Some(12.0), "shaping reads the logical size");
    }

    /// Ten slots whose elided labels layout leaves to paint to measure.
    fn slots_surface(lua: &Lua) -> ResolvedNode {
        let src = r##"local function label(name) return function(i)
                return text { width = 40, content = i .. name .. " too long to fit", elide = "end" }
            end end
            return panel { id = "bar", width = 400, height = 40, child = textfield {
                width = 400, height = 28, secure_submit = { capability = "lock", action = "authenticate" },
                mask_slots = { max = 10, filled = label("filled"), cursor = label("cursor"),
                    empty = function() return rect { width = 30, height = 28, children = { text { content = "own" } } } end } } }"##;
        resolved_surface(lua, src, LogicalSize { width: 400.0, height: 40.0 })
    }

    /// What it costs to build the list must not tell how much is typed, so an unlit slot is built too and
    /// dropped after: every label is measured before a key is pressed, and none for one.
    #[test]
    fn every_mask_slot_is_built_whatever_is_typed() {
        let tree = slots_surface(&Lua::new());
        let (id, target, shaping) = (tree.children[0].id, lock_target(), ShapingHandle::spawn());
        let build = |focus: &[FieldFocus]| {
            let list = build_with_control(&tree, 1.0, focus, None, &shaping);
            (drawn_text(&list).len(), shaping.census())
        };
        let (drawn, measured) = build(&[]);
        assert_eq!((drawn, measured.0), (10, 20), "each `empty`'s own, and both labels of each slot measured");
        let Some(PaintStyle::TextField { slots: Some(style), .. }) = &tree.children[0].paint else { panic!() };
        let mut levels = node::SlotLevels::default();
        for (count, drawn) in [(0, 11), (5, 16), (10, 20)] {
            levels.step(count, style, std::time::Instant::now());
            let focus = FieldFocus::Masked { id, target: &target, filled: count, slots: &levels.0, revealed: None };
            assert_eq!(build(&[focus]), (drawn, measured), "{count} typed");
        }
    }

    /// The table is copied raw once, so paint counts a slot's templates as the scene built them.
    #[test]
    fn a_mask_slots_table_is_read_once() {
        let src = r##"local reads = 0
            local function box() return rect { width = 9, height = 9 } end
            local slots = setmetatable({ max = 1, empty = box, filled = box }, { __index = function(_, key)
                if key == "cursor" then reads = reads + 1; return reads > 1 and box or nil end
            end })
            return panel { id = "bar", width = 200, height = 40, child = textfield { width = 200, mask_slots = slots,
                secure_submit = { capability = "lock", action = "authenticate" } } }"##;
        let tree = resolved_surface(&Lua::new(), src, LogicalSize { width: 200.0, height: 40.0 });
        let Some(PaintStyle::TextField { slots: Some(style), .. }) = &tree.children[0].paint else { panic!() };
        assert_eq!((style.cursor, tree.children[0].children[0].children[0].children.len()), (false, 1));
    }
}
