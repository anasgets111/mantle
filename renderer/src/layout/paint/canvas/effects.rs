//! Shadows, content blur, backdrop blur and blends: the draws that read or filter pixels through
//! pooled targets.

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, Color, CompositeOperation, ImageId, Paint, Path, RenderTarget, Solidity};
use glow::HasContext;

use crate::geometry::{LogicalRect, PhysicalRect};
use crate::layout::node::{self, EdgeInsets, Radii, Rgba};
use crate::layout::paint::shader;
use crate::text::atlas::TextPainter;

use super::super::{
    LayerShader, UNCLIPPED, any_draw_matches, command_bounds, grow, reads_under, shadow_rect, transformed, volatile,
};
use super::offscreen::{
    aligned, apply_mask, draw_into, fill_pooled, offscreen, pooled_paint, release_scratch, scratch,
};
use super::shape::{box_path, cut_band};
use super::vector_path::femtovg_path;
use super::{Draw, DrawCmd, Frame, Shaders, Walk, fill_image, flush};
use crate::layout::node::shape::inset;
use kurbo::Shape as _;
use linesweeper::BinaryOp;

/// A shadow's gradient: its feather and its colour solid and at zero alpha. A ramp across 3 sigma
/// is within 14/255 of the layer path's Gaussian; matching its slope instead, 22. The feather is
/// floored at NanoVG's 1, since the gradient divides by it.
fn shadow_gradient(shadow: node::Shadow) -> (f32, Color, Color) {
    let Rgba { r, g, b, .. } = shadow.color;
    ((1.5 * shadow.blur).max(1.0), Color::from(shadow.color), Color::rgbaf(r, g, b, 0.0))
}

/// A round box's shadow (ADR-0254), cut out under the box when `knockout` (ADR-0260): femtovg's
/// box gradient fades from the colour to nothing across 3 sigma centred on the spread box's edge.
pub(super) fn paint_shadow(
    canvas: &mut Canvas<OpenGl>,
    rect: LogicalRect,
    shadow: node::Shadow,
    own: &Radii,
    knockout: bool,
) {
    let cast = shadow_rect(rect, rect, shadow);
    // The gradient is at half strength on a box with no area.
    if cast.is_empty() {
        return;
    }
    let LogicalRect { x, y, width, height } = cast;
    let (feather, color, clear) = shadow_gradient(shadow);
    // A signed distance past half the box is positive everywhere, so the gradient would paint nothing.
    // The gradient has one radius, so unequal corners cast the shadow of their mean.
    let radius = spread_radius(own.0.iter().sum::<f32>() / 4.0, shadow.spread).min(width.min(height) / 2.0);
    let paint = Paint::box_gradient(x, y, width, height, radius, feather, color, clear);
    let reach = grow(cast, feather / 2.0);
    let path =
        if knockout && !rect.is_empty() { knocked_out(rect, own, reach) } else { box_path(reach, &Radii::default()) };
    canvas.fill_path(&path, &paint);
}

/// An `inset` shadow (ADR-0331): the padding box, filled with `shadow.color` everywhere outside a
/// hole that is the box moved by `offset` and shrunk by `spread`, feathered like [`paint_shadow`].
/// The fill's path is the padding outline, so the shape clips it and smoothed corners follow.
/// ponytail: the hole is one mean radius, so unequal corners and a scoop shade as a round hole.
pub(super) fn paint_inset_shadow(
    canvas: &mut Canvas<OpenGl>,
    rect: LogicalRect,
    shadow: node::Shadow,
    own: &Radii,
    widths: EdgeInsets,
) {
    let pad = LogicalRect {
        x: rect.x + widths.left,
        y: rect.y + widths.top,
        width: rect.width - widths.left - widths.right,
        height: rect.height - widths.top - widths.bottom,
    };
    if pad.width <= 0.0 || pad.height <= 0.0 {
        return;
    }
    // A corner's inner radius is its radius less the wider border it meets; sign keeps a scoop a scoop.
    let [tl, tr, br, bl] = own.0;
    let shrink = |r: f32, a: f32, b: f32| r.signum() * (r.abs() - a.max(b)).max(0.0);
    let inner = Radii(
        [
            shrink(tl, widths.top, widths.left),
            shrink(tr, widths.top, widths.right),
            shrink(br, widths.bottom, widths.right),
            shrink(bl, widths.bottom, widths.left),
        ],
        own.1,
        None,
    );
    let hole = LogicalRect {
        x: pad.x + shadow.offset.0 + shadow.spread,
        y: pad.y + shadow.offset.1 + shadow.spread,
        width: (pad.width - 2.0 * shadow.spread).max(0.0),
        height: (pad.height - 2.0 * shadow.spread).max(0.0),
    };
    let mean = inner.0.iter().map(|r| r.abs()).sum::<f32>() / 4.0;
    let radius = spread_radius(mean, -shadow.spread).min(hole.width.min(hole.height) / 2.0);
    let (feather, color, clear) = shadow_gradient(shadow);
    // A gradient around a closed hole would still leave a pale line where it closed.
    let paint = if hole.is_empty() {
        Paint::color(color)
    } else {
        Paint::box_gradient(hole.x, hole.y, hole.width, hole.height, radius, feather, clear, color)
    };
    canvas.fill_path(&box_path(pad, &inner), &paint);
}

/// An `inset` shadow in a `shape`: all outside the contour moved by `offset` and in by `spread`,
/// cast like a layer's and cut to the contour inset by the border.
/// ponytail: an uncached offscreen and blur per shadow per paint; keep the cast as `draw_layer` does.
pub(super) fn paint_shape_inset(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    command: &DrawCmd,
    shape: &node::Shape,
    target: RenderTarget,
) {
    let Draw::InsetShadow { shadow, widths, .. } = &command.draw else { return };
    let (rect, clip) = (command.rect, command.clip);
    let (loops, voids) = (shape.polygon(rect, 0.25), shape.voids(rect));
    let mut hole = inset(&loops, f64::from(widths.top + shadow.spread));
    hole.apply_affine(kurbo::Affine::translate((f64::from(shadow.offset.0), f64::from(shadow.offset.1))));
    // Room for the blur to read solid shadow from past the clip's edges.
    let room = (1.5 * shadow.blur + shadow.offset.0.abs().max(shadow.offset.1.abs())).ceil() as i32 + 2;
    let (x0, y0) = (clip.x0 - room, clip.y0 - room);
    let size = ((clip.x1 - clip.x0 + 2 * room) as usize, (clip.y1 - clip.y0 + 2 * room) as usize);
    let snug = !aligned(painter.canvas_mut());
    let Some(content) = scratch(painter, walk, size, false) else { return };
    let canvas = painter.canvas_mut();
    draw_into(canvas, content, Some(size));
    canvas.translate(-x0 as f32, -y0 as f32);
    let mut outside =
        kurbo::Rect::new(f64::from(x0), f64::from(y0), f64::from(x0) + size.0 as f64, f64::from(y0) + size.1 as f64)
            .to_path(0.1);
    outside.extend(hole);
    canvas.fill_path(
        &femtovg_path(&outside, std::iter::once(false).chain(voids.iter().map(|void| !void))),
        &Paint::color(Color::black()),
    );
    canvas.restore();
    canvas.set_render_target(target);
    let Some((cast, _)) = cast_shadow(
        painter,
        walk,
        content,
        (clip_rect(x0, y0, size), clip_rect(x0, y0, size)),
        *shadow,
        target,
        snug,
        true,
    ) else {
        return;
    };
    let (pad, voids) = if voids.contains(&true) && widths.top > 0.0 {
        let Some(cut) = cut_band(shape, rect, f64::from(widths.top), BinaryOp::Difference) else { return };
        cut
    } else {
        (inset(&loops, f64::from(widths.top)), voids)
    };
    let pad = femtovg_path(&pad, voids.into_iter());
    let at = LogicalRect { x: x0 as f32, y: y0 as f32, width: size.0 as f32, height: size.1 as f32 };
    let paint = pooled_paint(painter.canvas_mut(), cast, size, at, 1.0);
    painter.canvas_mut().fill_path(&pad, &paint);
}

/// CSS's corner radius of a shadow spread from a box's: a square corner stays square.
fn spread_radius(radius: f32, spread: f32) -> f32 {
    let k = if radius < spread { 1.0 + (radius / spread - 1.0).powi(3) } else { 1.0 };
    (radius + spread * k).max(0.0)
}

/// `outside` with the box cut out, which is where a box shadow draws (ADR-0260). femtovg fringes the
/// outer rect's edge over the fill, so it sits 2px clear of both, where the ramp is already zero.
fn knocked_out(rect: LogicalRect, radius: &Radii, outside: LogicalRect) -> Path {
    let (x0, y0) = (outside.x.min(rect.x) - 2.0, outside.y.min(rect.y) - 2.0);
    let x1 = (outside.x + outside.width).max(rect.x + rect.width) + 2.0;
    let y1 = (outside.y + outside.height).max(rect.y + rect.height) + 2.0;
    let mut path = match &radius.2 {
        // Every loop turned over, a void's too, or the body under a hole's loop is not cut out.
        Some(outline) => femtovg_path(&outline.bez(rect), outline.voids(rect).into_iter().map(|void| !void)),
        None => {
            let mut path = box_path(rect, radius);
            path.solidity(Solidity::Hole);
            path
        }
    };
    path.rect(x0, y0, x1 - x0, y1 - y0);
    path.solidity(Solidity::Solid);
    path
}

/// A subtree under its own `effect.shader`, shadows, `effect.blur` and colour filters (ADR-0254,
/// ADR-0334, ADR-0336), each a pass into pooled targets. An unchanged layer composites what it
/// last finished (ADR-0258).
pub(super) fn draw_layer(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    command: &DrawCmd,
    target: RenderTarget,
    frame: Frame,
) {
    let Draw::Layer { effect, shader, silhouette, alpha, commands } = &command.draw else { return };
    let (node::Effect { shadows, blur, tone, .. }, silhouette) = (&**effect, *silhouette);
    let (rect, clip) = (command.rect, command.clip);
    let size = rect_size(clip);
    let area = clip.to_logical();
    // Composited at whole pixels under the transform in force now; a shadow moved or spread off
    // them samples its cast between texels (ADR-0370).
    let snug = !aligned(painter.canvas_mut());
    let exact = |at: LogicalRect| {
        at.width == area.width
            && at.height == area.height
            && (at.x - area.x).fract() == 0.0
            && (at.y - area.y).fract() == 0.0
    };
    let cast_snug = snug || shadows.iter().any(|shadow| !exact(shadow_rect(rect, area, *shadow)));
    // A layer kept with unpadded slack is redrawn once a transform puts it off whole pixels.
    let kept = painter.layer(walk.surface, command).filter(|(_, clamped, _)| !snug || *clamped);
    let mut content_area = area;
    let mut content_size = size;
    let (casts, content) = match kept {
        Some((kept, ..)) => kept,
        None => {
            let sharp = *blur < MIN_SIGMA && tone.is_identity();
            let cacheable = !any_draw_matches(commands, |draw| volatile(draw) || reads_under(draw));
            // A sampler still decoding draws blank or its last file under an unchanged command (ADR-0430).
            let waits = walk.images.waits();
            // Whole: the blur and the shadow read past the repaint's edge. Without a target the
            // subtree falls back into the parent, faded there (#117).
            // ponytail: GL-stage draws (a `shader` node, an image mid-cross, a backdrop shader) and colour
            // glyphs skip femtovg's alpha and stay unfaded there; upgrade: multiply it into their run's alpha.
            let fallback = Frame { fade: frame.fade * alpha, ..frame };
            let source_clip = (!sharp
                && shader.is_none()
                && !silhouette
                && cacheable
                && frame.fade == 1.0
                && *alpha == 1.0
                && walk.shaders.is_some())
            .then(|| tight_source_clip(commands, clip))
            .flatten();
            let cached_source =
                source_clip.and_then(|src| painter.layer_source(walk.surface, src, commands).map(|id| (id, src)));
            let (raw_content, source_clip, mut source_dirty, cache_this) = if let Some((content, src)) = cached_source {
                (content, src, false, false)
            } else {
                let tween_clip = source_clip.filter(|_| painter.layer_tweening(commands));
                let render_clip = tween_clip.unwrap_or(clip);
                // Filtered or silhouette sources are only read by clamping shaders, never sampled
                // directly by femtovg under a transform, so they stay in 64 px size classes (#198).
                let content_snug = snug && (sharp || walk.shaders.is_none()) && !silhouette;
                painter.canvas_mut().save();
                painter.canvas_mut().set_global_alpha(fallback.fade);
                let content = offscreen(
                    painter,
                    walk,
                    rect,
                    render_clip,
                    None,
                    None,
                    commands,
                    target,
                    fallback,
                    UNCLIPPED,
                    true,
                    content_snug,
                );
                painter.canvas_mut().restore();
                let Some(content) = content else { return };
                (content, render_clip, true, tween_clip.is_some())
            };
            // The shader's output is what the shadows, blur and colour filters see. A failed build
            // leaves the node as painted, and that frame uncached so only a revision retries.
            let shaded = shader
                .as_ref()
                .and_then(|shader| shaded(painter, walk, (raw_content, raw_content), size, command.rect, area, shader));
            let content = match shaded {
                Some(shaded) => {
                    release_scratch(painter, walk, raw_content);
                    source_dirty = false;
                    shaded
                }
                None => raw_content,
            };
            let mut content_read = false;
            let mut unblurred = false;
            let mut casts: Vec<ImageId> = shadows
                .iter()
                .map_while(|shadow| {
                    let (cast, blurred) = cast_shadow(
                        painter,
                        walk,
                        content,
                        (source_clip, clip),
                        *shadow,
                        target,
                        cast_snug,
                        source_dirty,
                    )?;
                    if blurred {
                        if source_dirty {
                            content_read = false;
                            source_dirty = false;
                        }
                    } else {
                        // Sharp shadow queued an unflushed femtovg read of `content`.
                        content_read = true;
                        unblurred |= walk.shaders.is_some() && shadow.blur / 2.0 >= MIN_SIGMA;
                    }
                    Some(cast)
                })
                .collect();
            let blurred =
                blurred(painter, walk, content, (source_clip, clip), (*blur, *tone), false, true, source_dirty);
            if blurred.is_some() && source_dirty {
                content_read = false;
            }
            // A filter a full pool refused leaves this frame unfiltered, not every frame after.
            let filtered = casts.len() == shadows.len()
                && !unblurred
                && sharp == blurred.is_none()
                && shader.is_none() == shaded.is_none();
            // All or none: the layers kept would be the top ones, the bottom ones missing. The partial
            // casts stay in `walk.scratch` and recycle with the frame.
            if casts.len() != shadows.len() {
                casts.clear();
            }
            let content = match blurred {
                Some(blurred) => {
                    // Only keep the source once the filter ran (and flushed `content` onto the GPU);
                    // otherwise return dead sources immediately unless a sharp shadow still reads it.
                    if cache_this && filtered && walk.images.waits() == waits {
                        walk.scratch.retain(|(id, _)| *id != content);
                        if let Some(old) = painter.keep_source(walk.surface, source_clip, commands, content) {
                            walk.scratch.push(old);
                        }
                    } else if !content_read {
                        release_scratch(painter, walk, content);
                    }
                    blurred
                }
                None => {
                    content_size = rect_size(source_clip);
                    content_area = source_clip.to_logical();
                    content
                }
            };
            // A glass reads what is under the layer's box, which this command does not name.
            if filtered && cacheable && walk.images.waits() == waits {
                walk.scratch.retain(|(id, _)| !casts.contains(id) && *id != content);
                let content_clamped = blurred.is_some() || painter.canvas_mut().image_size(content).ok() == Some(size);
                let casts_clamped = shadows.iter().zip(&casts).all(|(shadow, &id)| {
                    (walk.shaders.is_some() && shadow.blur / 2.0 >= MIN_SIGMA)
                        || painter.canvas_mut().image_size(id).ok() == Some(size)
                });
                let retired = painter.keep_layer(
                    walk.surface,
                    command,
                    (casts.clone(), content),
                    content_clamped && casts_clamped,
                    size,
                );
                walk.scratch.extend(retired);
            }
            (casts, content)
        }
    };
    // CSS paints the first shadow on top, so the last draws first.
    // ponytail: content shadows blend apart from the content; upgrade: composite both, blend once.
    for (shadow, &cast) in shadows.iter().zip(&casts).rev() {
        let at = shadow_rect(rect, area, *shadow);
        let blend = if shadow.blend == node::Blend::Normal { effect.blend } else { shadow.blend };
        match commands.as_slice() {
            // The hole's part outside `at` would take the cast's clamped edge.
            [DrawCmd { draw: Draw::Box { radius, .. }, .. }] if silhouette => {
                painter.canvas_mut().save();
                painter.canvas_mut().intersect_scissor(at.x, at.y, at.width, at.height);
                composite(painter, walk, (cast, size), at, &knocked_out(rect, radius, at), (clip, blend, *alpha));
                painter.canvas_mut().restore();
            }
            _ => composite(painter, walk, (cast, size), at, &box_path(at, &Radii::default()), (clip, blend, *alpha)),
        }
    }
    if !silhouette {
        let path = box_path(content_area, &Radii::default());
        composite(painter, walk, (content, content_size), content_area, &path, (clip, effect.blend, *alpha));
    }
}

pub(super) fn rect_size(rect: PhysicalRect) -> (usize, usize) {
    ((rect.x1 - rect.x0) as usize, (rect.y1 - rect.y0) as usize)
}

fn clip_rect(x0: i32, y0: i32, size: (usize, usize)) -> PhysicalRect {
    PhysicalRect { x0, y0, x1: x0 + size.0 as i32, y1: y0 + size.1 as i32 }
}

/// Tight bounds of `commands` inside `clip`, grown by 1 transparent pixel on every side strictly
/// inside `clip` so clamped blur reads past the content sample transparent zero, while edges cut by
/// `clip` keep `CLAMP_TO_EDGE` (#198).
fn tight_source_clip(commands: &[DrawCmd], clip: PhysicalRect) -> Option<PhysicalRect> {
    let bounds = commands.iter().map(command_bounds).filter(|r| !r.is_empty()).reduce(PhysicalRect::union)?;
    let inner = bounds.intersect(clip);
    if inner.is_empty() {
        return None;
    }
    Some(PhysicalRect {
        x0: if inner.x0 > clip.x0 { inner.x0 - 1 } else { clip.x0 },
        y0: if inner.y0 > clip.y0 { inner.y0 - 1 } else { clip.y0 },
        x1: if inner.x1 < clip.x1 { inner.x1 + 1 } else { clip.x1 },
        y1: if inner.y1 < clip.y1 { inner.y1 + 1 } else { clip.y1 },
    })
}

/// `image`'s used part laid over `at` and cut to `path`, onto the target by `blend` at `alpha`. A normal one is
/// drawn over; any other copies what the target holds under `area`, blends `image` with it in one
/// pass and puts the result in place of the copy. Drawn over without a GL context or a target.
fn composite(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    (image, used): (ImageId, (usize, usize)),
    at: LogicalRect,
    path: &Path,
    (area, blend, alpha): (PhysicalRect, node::Blend, f32),
) {
    let blended = if blend == node::Blend::Normal {
        None
    } else {
        read_target(painter, walk, area).and_then(|read| {
            let target = scratch(painter, walk, read.size, read.snug)?;
            // A target texel `(s, t)` to the image's, both with rows bottom up as GL keeps them.
            let to_image = |s: f32, t: f32| {
                let (x, y) = read.point(s, 1.0 - t);
                [(x - at.x) / at.width, 1.0 - (y - at.y) / at.height]
            };
            let ([x, y], [ux, uy], [vx, vy]) = (to_image(0.0, 0.0), to_image(1.0, 0.0), to_image(0.0, 1.0));
            let map = [ux - x, uy - y, 0.0, vx - x, vy - y, 0.0, x, y, 1.0];
            let (backdrop, sizes, mode) = (read.copy, [read.size, used], blend as i32);
            let pass = shader::BlendPass { backdrop, source: image, target, sizes, map, mode };
            let Shaders { gl, stage } = walk.shaders.as_mut()?;
            // SAFETY: `Shaders` is built only with `gl` current on this thread and shared with the canvas.
            unsafe { stage.blend(gl, painter.canvas_mut(), &pass) }.then(|| read.paint(target, alpha))
        })
    };
    let canvas = painter.canvas_mut();
    match blended {
        Some(paint) => replace(canvas, path, &paint, alpha),
        None => canvas.fill_path(path, &pooled_paint(canvas, image, used, at, alpha)),
    }
}

/// `content` and its `blurred` copy through `effect.shader` into a scratch the size of `area`, the
/// box `rect` seen through it, and transparent outside `shader.area`; `None` when the program or a target is missing.
fn shaded(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    (content, blurred): (ImageId, ImageId),
    size: (usize, usize),
    rect: LogicalRect,
    area: LogicalRect,
    shader: &LayerShader,
) -> Option<ImageId> {
    // A box with no area has no `v_uv` to place.
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let snug = painter.canvas_mut().image_size(content).ok() == Some(size);
    let target = scratch(painter, walk, size, snug)?;
    let scale = walk.scale;
    let Shaders { gl, stage } = walk.shaders.as_mut()?;
    let images = super::sampler_images(painter.canvas_mut(), walk.images, &shader.images);
    let drawn = area.intersect(shader.area.to_logical());
    let run = shader::ContentRun {
        input: content,
        blurred,
        target,
        size,
        rect: [
            (area.x - rect.x) / rect.width,
            (area.y - rect.y) / rect.height,
            area.width / rect.width,
            area.height / rect.height,
        ],
        drawn: [
            (drawn.x - area.x) / area.width,
            (drawn.y - area.y) / area.height,
            drawn.width.max(0.0) / area.width,
            drawn.height.max(0.0) / area.height,
        ],
        logical_size: (rect.width / scale, rect.height / scale),
        radii: (shader.radius.clone() * (1.0 / scale)).fit(rect.width / scale, rect.height / scale),
        progress: shader.progress,
        params: &shader.params,
        images: &images,
    };
    // SAFETY: `Shaders` is built only with `gl` current on this thread and shared with the canvas.
    unsafe { stage.content(gl, painter.canvas_mut(), &shader.source, &run) }.then_some(target)
}

/// `shader`'s blur divides by `u_sigma`.
const MIN_SIGMA: f32 = 0.01;

/// `source` (covering `source_clip`) blurred by `sigma` into `target_clip`, then recoloured by
/// `tone` in the same last pass; `None` when both are off, or the filter could not run.
/// When `pad_slack` is set, the final pass fills the allocated target's slack with clamped edges.
#[allow(clippy::too_many_arguments)]
fn blurred(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    source: ImageId,
    (source_clip, target_clip): (PhysicalRect, PhysicalRect),
    (sigma, tone): (f32, node::Tone),
    snug: bool,
    pad_slack: bool,
    flush: bool,
) -> Option<ImageId> {
    if sigma < MIN_SIGMA && tone.is_identity() {
        return None;
    }
    let size = rect_size(target_clip);
    let image = scratch(painter, walk, size, snug)?;
    // A power of two keeps the kernel within 4 to 8 texels at any sigma.
    let factor = 1 << (sigma / 4.0).log2().max(0.0) as u32;
    gaussian(painter, walk, source, image, (source_clip, target_clip), (sigma, tone), factor, pad_slack, flush)
        .then_some(image)
}

/// Maps `(target_clip.x0, target_clip.y1)` (GL bottom-left, matching the halving and upsample
/// passes' `origin = [0, 0]`) spanning `target_span` into `source_clip`'s GL UV space.
fn source_mapping(
    source_clip: PhysicalRect,
    target_clip: PhysicalRect,
    target_span: (usize, usize),
) -> ([f32; 2], [f32; 2]) {
    let (sw, sh) = rect_size(source_clip);
    let (sw, sh) = (sw as f32, sh as f32);
    let origin = [(target_clip.x0 - source_clip.x0) as f32 / sw, (source_clip.y1 - target_clip.y1) as f32 / sh];
    let extent = [target_span.0 as f32 / sw, target_span.1 as f32 / sh];
    (origin, extent)
}

/// Blurs `source` (covering `source_clip`) into `target` (covering `target_clip`), at `1 / factor`
/// of `target_clip`'s size: halved, blurred across and down, and stretched back (ADR-0262).
/// `false` without a GL context or a target. Intermediate scratch targets are returned immediately
/// after `stage.blur` runs (or on early bail-out) so later layers in the same frame reuse them.
#[allow(clippy::too_many_arguments)]
fn gaussian(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    source: ImageId,
    target: ImageId,
    (source_clip, target_clip): (PhysicalRect, PhysicalRect),
    (sigma, tone): (f32, node::Tone),
    factor: usize,
    pad_slack: bool,
    flush: bool,
) -> bool {
    use shader::BlurPass;
    if walk.shaders.is_none() {
        return false;
    }
    let size = rect_size(target_clip);
    let source_size = rect_size(source_clip);
    let mut temps = Vec::new();
    let release_temps = |painter: &mut TextPainter, walk: &mut Walk<'_, '_>, temps: Vec<ImageId>| {
        for id in temps {
            release_scratch(painter, walk, id);
        }
    };
    // Each halving reads whole 2x2 blocks, the last one past an odd edge, so a low texel spans
    // exactly `factor` pixels.
    let (mut passes, mut from, mut at) = (Vec::new(), (source, source_size), 1);
    // A plain copy of `sizes[0]` into `sizes[1]`; each pass below overrides what it uses.
    let pass = |source, target, sizes| BlurPass {
        source,
        target,
        sizes,
        origin: [0.0; 2],
        extent: [1.0; 2],
        axis: [0.0; 2],
        sigma: 0.0,
        tone: node::Tone::default(),
        pad_slack: false,
    };
    let mut cur_size = size;
    while at < factor {
        at *= 2;
        let half = (cur_size.0.div_ceil(2), cur_size.1.div_ceil(2));
        let Some(image) = scratch(painter, walk, half, false) else {
            release_temps(painter, walk, temps);
            return false;
        };
        temps.push(image);
        let (origin, extent) = if passes.is_empty() {
            source_mapping(source_clip, target_clip, (2 * half.0, 2 * half.1))
        } else {
            ([0.0; 2], [(2 * half.0) as f32 / from.1.0 as f32, (2 * half.1) as f32 / from.1.1 as f32])
        };
        passes.push(BlurPass { origin, extent, ..pass(from.0, image, [from.1, half]) });
        from = (image, half);
        cur_size = half;
    }
    let (from, low) = from;
    if sigma < MIN_SIGMA {
        // A colour filter alone is one bilinear read.
        let (origin, extent) = source_mapping(source_clip, target_clip, size);
        passes.push(BlurPass { origin, extent, tone, pad_slack, ..pass(source, target, [source_size, size]) });
    } else {
        let Some(across) = scratch(painter, walk, cur_size, false) else {
            release_temps(painter, walk, temps);
            return false;
        };
        temps.push(across);
        // The halvings add a `factor`-wide box's variance and the stretch a tent's.
        let f = factor as f32;
        let spread = if factor == 1 { 0.0 } else { (3.0 * f * f - 1.0) / 12.0 };
        let sigma = (sigma * sigma - spread).max(0.0).sqrt() / f;
        let down = if factor == 1 { target } else { from };
        // The colour filter rides the pass that writes `target`.
        let down_tone = if factor == 1 { tone } else { node::Tone::default() };
        let (origin, extent) =
            if factor == 1 { source_mapping(source_clip, target_clip, size) } else { ([0.0; 2], [1.0; 2]) };
        passes.push(BlurPass { origin, extent, axis: [1.0, 0.0], sigma, ..pass(from, across, [low, cur_size]) });
        passes.push(BlurPass {
            axis: [0.0, 1.0],
            sigma,
            tone: down_tone,
            pad_slack: factor == 1 && pad_slack,
            ..pass(across, down, [cur_size; 2])
        });
        if factor > 1 {
            let extent = [size.0 as f32 / (factor * cur_size.0) as f32, size.1 as f32 / (factor * cur_size.1) as f32];
            passes.push(BlurPass { extent, tone, pad_slack, ..pass(down, target, [cur_size, size]) });
        }
    }
    let drew = walk.shaders.as_mut().is_some_and(|Shaders { gl, stage }| {
        // SAFETY: `Shaders` is built only with `gl` current on this thread and shared with the canvas.
        unsafe { stage.blur(gl, painter.canvas_mut(), &passes, flush) }
    });
    release_temps(painter, walk, temps);
    drew
}

/// `content` (covering `source_clip`) blurred into `target_clip`, then recoloured by `SourceIn`
/// keeping each pixel's alpha (ADR-0254), and whether the blur ran; without it the cast is sharp.
#[allow(clippy::too_many_arguments)]
fn cast_shadow(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    content: ImageId,
    (source_clip, target_clip): (PhysicalRect, PhysicalRect),
    shadow: node::Shadow,
    target: RenderTarget,
    snug: bool,
    flush: bool,
) -> Option<(ImageId, bool)> {
    let sigma = shadow.blur / 2.0;
    let size = rect_size(target_clip);
    let blurred =
        blurred(painter, walk, content, (source_clip, target_clip), (sigma, node::Tone::default()), false, true, flush);
    let cast = blurred.or_else(|| scratch(painter, walk, size, snug))?;
    let canvas = painter.canvas_mut();
    let alloc = if blurred.is_some() { canvas.image_size(cast).unwrap_or(size) } else { size };
    let mut whole = Path::new();
    whole.rect(0.0, 0.0, alloc.0 as f32, alloc.1 as f32);
    draw_into(canvas, cast, None);
    if blurred.is_none() {
        canvas.clear_rect(0, 0, size.0 as u32, size.1 as u32, Color::rgbaf(0.0, 0.0, 0.0, 0.0));
        let source_size = rect_size(source_clip);
        let at = LogicalRect {
            x: (source_clip.x0 - target_clip.x0) as f32,
            y: (source_clip.y0 - target_clip.y0) as f32,
            width: source_size.0 as f32,
            height: source_size.1 as f32,
        };
        canvas.fill_path(&box_path(at, &Radii::default()), &pooled_paint(canvas, content, source_size, at, 1.0));
    }
    canvas.global_composite_operation(CompositeOperation::SourceIn);
    canvas.fill_path(&whole, &Paint::color(shadow.color.into()));
    canvas.restore();
    canvas.set_render_target(target);
    Some((cast, blurred.is_some()))
}

/// Blurs and recolours (sigma and tone) what the current target holds under the command's clip,
/// the 3 sigma the blur reads, into the box (ADR-0256). A `shader` reads the copy and the filtered
/// copy instead and its output replaces the whole area, so it must return the input to leave a pixel.
pub(super) fn draw_backdrop(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    command: &DrawCmd,
    target: RenderTarget,
) {
    let Draw::Backdrop { sigma, tone, radius, alpha, shader, mask, desktop } = &command.draw else { return };
    // Nothing while a capture is coming, so the first one sees the desktop through this box; with
    // none coming, the surface's own pixels alone, as `input = "backdrop"`.
    let desktop = match *desktop {
        Some(node) if walk.captures.awaits(node) => return,
        Some(node) => walk.captures.get(node).map(|(image, ..)| image),
        None => None,
    };
    let (rect, clip, alpha) = (command.rect, command.clip, *alpha);
    let Some(read) = read_target(painter, walk, clip) else { return };
    if let Some(image) = desktop {
        // The capture covers the read area: stretched under the surface's own pixels there.
        let canvas = painter.canvas_mut();
        draw_into(canvas, read.copy, None);
        canvas.global_composite_operation(CompositeOperation::DestinationOver);
        let (width, height) = (read.size.0 as f32, read.size.1 as f32);
        fill_image(canvas, image, LogicalRect { x: 0.0, y: 0.0, width, height });
        canvas.restore();
        canvas.set_render_target(target);
    }
    let read_rect = clip_rect(0, 0, read.size);
    // `read_target` flushed, and only a desktop capture has queued work since. Without one the blur
    // skips its own flush, 11 us a glass on NVIDIA (#196). The next flush still opens on a program
    // switch (ADR-0256 decision 8): the queue still starts with the zero-area fill `read_target`'s
    // flush left, and the stage puts back every GL state it changes.
    let flush = desktop.is_some();
    let frost = (*sigma > 0.0 || !tone.is_identity()).then(|| {
        blurred(painter, walk, read.copy, (read_rect, read_rect), (*sigma, *tone), read.snug, false, flush)
            .unwrap_or(read.copy)
    });
    if shader.is_none()
        && let Some(frost) = frost
        && frost != read.copy
    {
        release_scratch(painter, walk, read.copy);
    }
    let area = clip.to_logical();
    let inputs = (read.copy, frost.unwrap_or(read.copy));
    // A program that fails to build leaves the frost.
    let out = shader.as_ref().and_then(|shader| shaded(painter, walk, inputs, read.size, rect, read.at, shader));
    // Presented: the output held to the cap, nothing where it is the desktop; a failed pass draws nothing,
    // as the raw output is an opaque copy of the desktop, which freezes.
    let out = match (out, desktop) {
        (Some(out), Some(desktop)) => match present(painter, walk, &read, desktop, out) {
            Some(out) => Some(out),
            None => return,
        },
        (out, _) => out,
    };
    let (image, path) = match (out, frost) {
        (Some(out), _) => (out, box_path(area, &Radii::default())),
        (None, Some(frost)) => (frost, box_path(rect, radius)),
        (None, None) => return,
    };
    // ponytail: crossfade, so a large sigma reads as a blend, not a falling radius; upgrade: mip-chain blur.
    // An image the mask could not be drawn into shows whole.
    let faded = mask.as_ref().and_then(|mask| faded(painter, walk, &read, image, rect, mask, target));
    let canvas = painter.canvas_mut();
    match faded {
        // Its alpha is the mask's, so the ground it covers is cut by `alpha * mask` too.
        Some(faded) => {
            let paint = read.paint(faded, alpha);
            replace_with(canvas, &path, &paint, &paint)
        }
        None => replace(canvas, &path, &read.paint(image, alpha), alpha),
    }
}

/// A shader's `out` as presented over the `desktop` capture.
fn present(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    read: &Read,
    desktop: ImageId,
    out: ImageId,
) -> Option<ImageId> {
    let target = scratch(painter, walk, read.size, read.snug)?;
    // The capture is top-down and a scratch is bottom-up, as `composite` maps its image.
    let map = [1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 1.0];
    let sizes = [read.size, painter.canvas_mut().image_size(desktop).ok()?];
    let pass = shader::BlendPass { backdrop: out, source: desktop, target, sizes, map, mode: shader::PRESENT };
    let Shaders { gl, stage } = walk.shaders.as_mut()?;
    // SAFETY: `Shaders` is built only with `gl` current on this thread and shared with the canvas.
    unsafe { stage.blend(gl, painter.canvas_mut(), &pass) }.then_some(target)
}

/// `image`, one of a read's pixels, with its alpha scaled by `mask` over `rect`.
fn faded(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    read: &Read,
    image: ImageId,
    rect: LogicalRect,
    mask: &(node::Mask, (u32, u32)),
    target: RenderTarget,
) -> Option<ImageId> {
    let faded = scratch(painter, walk, read.size, read.snug)?;
    let (width, height) = (read.size.0 as f32, read.size.1 as f32);
    let canvas = painter.canvas_mut();
    draw_into(canvas, faded, Some(read.size));
    fill_pooled(canvas, image, read.size);
    // The mask is placed in the box's coordinates, so draw it under the read's own transform.
    canvas.set_transform(&read.view);
    let back = read.view.inverse();
    let mut whole = Path::new();
    for (i, (x, y)) in [(0.0, 0.0), (width, 0.0), (width, height), (0.0, height)].into_iter().enumerate() {
        let (x, y) = back.transform_point(x, y);
        if i == 0 { whole.move_to(x, y) } else { whole.line_to(x, y) }
    }
    whole.close();
    apply_mask(painter, walk, rect, &whole, mask);
    let canvas = painter.canvas_mut();
    canvas.restore();
    canvas.set_render_target(target);
    Some(faded)
}

/// A copy of the target's pixels under an area, and where it lies in the coordinates in force
/// when it was read: `at` turned by `angle` about its corner. A scratch laid back through
/// [`Read::paint`] is taken `snug` as the copy was, so allocated at `alloc`.
pub(super) struct Read {
    pub(super) copy: ImageId,
    pub(super) size: (usize, usize),
    pub(super) snug: bool,
    alloc: (usize, usize),
    at: LogicalRect,
    angle: f32,
    /// The transform that draws the box's coordinates onto the copy's pixels.
    view: femtovg::Transform2D,
}

impl Read {
    /// The paint that lays an image of `size` back where the pixels were read.
    pub(super) fn paint(&self, image: ImageId, alpha: f32) -> Paint {
        let width = self.at.width / self.size.0 as f32 * self.alloc.0 as f32;
        let height = self.at.height / self.size.1 as f32 * self.alloc.1 as f32;
        Paint::image(image, self.at.x, self.at.y, width, height, self.angle, alpha)
    }

    /// The point `(u, v)` of the copy, in fractions from its top-left, where it was read.
    fn point(&self, u: f32, v: f32) -> (f32, f32) {
        let (sin, cos) = self.angle.sin_cos();
        let (dx, dy) = (u * self.at.width, v * self.at.height);
        (self.at.x + dx * cos - dy * sin, self.at.y + dx * sin + dy * cos)
    }
}

/// The current target's pixels under `area`, copied to a scratch, under the transform in force
/// now. `None` without a GL context: femtovg cannot read a target.
pub(super) fn read_target(painter: &mut TextPainter, walk: &mut Walk<'_, '_>, area: PhysicalRect) -> Option<Read> {
    let gl = walk.shaders.as_ref()?.gl;
    let canvas = painter.canvas_mut();
    let to_target = canvas.transform();
    let whole = PhysicalRect { x0: 0, y0: 0, x1: canvas.width() as i32, y1: canvas.height() as i32 };
    let region = transformed(to_target.0, area).intersect(whole);
    if region.is_empty() {
        return None;
    }
    let size = rect_size(region);
    // Laid back texel on pixel unless a non-uniform scale meets a rotation (below), where the
    // paint samples between texels and so would reach a pooled copy's slack (ADR-0370).
    let [a, b, c, d, ..] = to_target.0;
    let snug = !((b == 0.0 && c == 0.0) || (a == d && b == -c));
    let copy = scratch(painter, walk, size, snug)?;
    let into = painter.scratch_framebuffer(copy)?;
    let canvas = painter.canvas_mut();
    let alloc = canvas.image_size(copy).ok()?;
    flush(canvas);
    // SAFETY: `paint_surface` made this context current, the flush left the target bound, and
    // femtovg's next flush rebinds every texture unit it uses.
    // A blit, not `glCopyTexSubImage2D`: NVIDIA 615 stages that copy through a CPU buffer the size
    // of the read and keeps it for the context's life, 14.7 MiB after one full-screen frost.
    unsafe {
        let target = gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(into));
        // GL rows run bottom up in a target and in a `FLIP_Y` image alike, whose used part is its top.
        let (x0, y0, width, rows) = (region.x0, whole.y1 - region.y1, size.0 as i32, size.1 as i32);
        let top = alloc.1 as i32;
        let mask = glow::COLOR_BUFFER_BIT;
        gl.blit_framebuffer(x0, y0, x0 + width, y0 + rows, 0, top - rows, width, top, mask, glow::NEAREST);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, target);
    }
    // ponytail: approximate where a non-uniform `scale` meets a `rotate`, whose inverse skews and
    // an image paint cannot. Upgrade path: a raw-GL quad, as the shader stage draws.
    let from_target = to_target.inverse();
    let (x, y) = from_target.transform_point(region.x0 as f32, region.y0 as f32);
    let [a, b, c, d, ..] = from_target.0;
    let angle = b.atan2(a);
    let (sin, cos) = angle.sin_cos();
    let (width, height) = (size.0 as f32 * a.hypot(b), size.1 as f32 * (d * cos - c * sin));
    let mut view = to_target;
    view.0[4] -= region.x0 as f32;
    view.0[5] -= region.y0 as f32;
    Some(Read { copy, size, snug, alloc, at: LogicalRect { x, y, width, height }, angle, view })
}

/// Fills `path` with `paint` in place of what is there, a lerp by `alpha`: source-over would show
/// a translucent ground through it.
pub(super) fn replace(canvas: &mut Canvas<OpenGl>, path: &Path, paint: &Paint, alpha: f32) {
    replace_with(canvas, path, &Paint::color(Color::rgbaf(0.0, 0.0, 0.0, alpha)), paint);
}

/// [`replace`] with the ground cut by the alpha of `cut` in place of a flat one.
fn replace_with(canvas: &mut Canvas<OpenGl>, path: &Path, cut: &Paint, paint: &Paint) {
    canvas.save();
    canvas.global_composite_operation(CompositeOperation::DestinationOut);
    canvas.fill_path(path, cut);
    canvas.global_composite_operation(CompositeOperation::Lighter);
    canvas.fill_path(path, paint);
    canvas.restore();
}

#[cfg(test)]
mod tests {
    use super::super::tests::{paint_with_gl, pixel_at, surface_96x64, test_gl, test_painter};
    use super::super::*;
    use super::*;

    use femtovg::{ImageFlags, PixelFormat};
    use mlua::Lua;

    use super::super::shape::fill_rect;
    use crate::layout::node::Fill;
    use crate::layout::paint::tests::{find_draw, resolved_surface};
    use crate::layout::scene::LogicalSize;

    /// A 32px box at (16, 16) on a white 64x96 panel, painted with `effect` properties and read
    /// down its middle column.
    fn paint_effect(effect: &str) -> Option<[(u8, u8, u8, u8); 8]> {
        paint_effect_at(effect, &[8, 20, 32, 40, 50, 56, 64, 76].map(|y| (32, y)))?.try_into().ok()
    }

    fn paint_effect_at(effect: &str, points: &[(usize, usize)]) -> Option<Vec<(u8, u8, u8, u8)>> {
        let src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 96, background = "#FFFFFFFF",
                padding = {{ top = 16, left = 16 }}, child = rect {{ width = 32, height = 32, {effect} }} }}"##
        );
        paint_with_gl(&src, (64, 96), points)
    }

    fn near(actual: (u8, u8, u8, u8), expected: (u8, u8, u8)) -> bool {
        let close = |a: u8, e: u8| a.abs_diff(e) <= 3;
        close(actual.0, expected.0) && close(actual.1, expected.1) && close(actual.2, expected.2)
    }

    /// A box at (16, 16) whose `shape` hangs a tail to y = 56 below its centre: the fill, a border, an
    /// inset shadow, a knocked-out shadow, a backdrop and a rounded clip all take the one contour, so
    /// the tail is filled, its base carries no line, and its sides carry the band.
    #[test]
    fn a_shape_with_a_tail_is_one_contour_to_every_paint() {
        use crate::layout::node::shape::TAIL;
        let (red, white, black, pink) = ((255, 0, 0), (255, 255, 255), (0, 0, 0), (255, 127, 127));
        let (tail, base, below_base, edge, side, beside, top) =
            ((32, 51), (32, 47), (32, 48), (47, 32), (34, 52), (37, 54), (32, 20));
        let at =
            |effect: &str, points: &[(usize, usize)]| paint_effect_at(&format!("shape = {TAIL}, {effect}"), points);
        let fill = r##"background = "#FF0000FF""##;
        let border = format!(r##"{fill}, border_width = 2, border_color = "#000000FF""##);
        let inset = format!(r##"{fill}, shadows = {{ {{ inset = true, spread = 2, color = "#000000FF" }} }}"##);
        for (what, effect) in [("border", &border), ("inset", &inset)] {
            let Some(px) = at(effect, &[tail, base, below_base, edge, side, beside]) else { return };
            assert!(near(px[0], red) && near(px[1], red) && near(px[2], red), "{what}: a filled tail, no seam: {px:?}");
            assert!(near(px[3], black) && near(px[4], black), "{what}: the band runs down the tail: {px:?}");
            assert!(near(px[5], white), "{what}: nothing beside it: {px:?}");
        }
        let cast = r##"background = "#FF000080", shadows = { { offset = { y = 16 } } }"##;
        let Some(px) = at(cast, &[tail, base, top, (32, 67), (40, 60)]) else { return };
        assert!(px[..3].iter().all(|&p| near(p, pink)), "the body over no shadow: {px:?}");
        assert!(near(px[3], black) && near(px[4], black), "the tail and box cast: {px:?}");
        let Some(px) = at("effect = { backdrop = { brightness = 0 } }", &[tail, top, beside, (16, 16)]) else { return };
        assert!(near(px[0], black) && near(px[1], black), "the backdrop fills the tail: {px:?}");
        assert!(near(px[2], white) && near(px[3], white), "and stops at the contour: {px:?}");
        let clip = r##"clip = "rounded", children = { rect { width = 32, height = 32, background = "#0000FFFF" } }"##;
        let Some(px) = at(clip, &[top, (16, 16)]) else { return };
        assert!(near(px[0], (0, 0, 255)) && near(px[1], white), "children cut to the contour: {px:?}");
    }

    /// Holes subtract their union in paint: the overlap of two holes and a hole across the edge stay
    /// empty; a border wider than the gap between a hole and the edge stays in the card; and an
    /// offset shadow under a translucent card darkens no part of its body.
    #[test]
    fn a_punched_card_paints_nothing_in_its_holes() {
        let (red, white, pink) = ((255, 0, 0), (255, 255, 255), (255, 127, 127));
        let punched = format!("shape = {}", crate::layout::node::shape::PUNCHED);
        // The overlap, the straddling hole inside the box, a hole, and the body.
        let points = [(28, 27), (43, 18), (21, 24), (40, 40)];
        let fill = format!(r##"{punched}, background = "#FF0000FF""##);
        let Some(px) = paint_effect_at(&fill, &points) else { return };
        assert!(px[..3].iter().all(|&p| near(p, white)) && near(px[3], red), "fill: {px:?}");
        let border = format!(r##"{fill}, border_width = 8, border_color = "#000000FF""##);
        let Some(px) = paint_effect_at(&border, &points) else { return };
        assert!(px[..3].iter().all(|&p| near(p, white)), "border: {px:?}");
        // The border grows a hole past the box's edge and over its neighbour: neither shades.
        let inset = format!(r##"{border}, shadows = {{ {{ inset = true, spread = 2, color = "#000000FF" }} }}"##);
        let Some(px) = paint_effect_at(&inset, &[(22, 22), (14, 14), (28, 27)]) else { return };
        assert!(px.iter().all(|&p| near(p, white)), "an inset shadow under the border: {px:?}");
        let cast = format!(r##"{punched}, background = "#FF000080", shadows = {{ {{ offset = {{ y = 16 }} }} }}"##);
        let Some(px) = paint_effect_at(&cast, &[(40, 40), (18, 46)]) else { return };
        assert!(near(px[0], pink) && near(px[1], pink), "the body over no shadow: {px:?}");
    }

    /// ADR-0331. An inset shadow darkens a band just inside the edge and leaves the centre, the
    /// pixel outside a round corner, and the ground alone; `offset` moves the band, a fractional
    /// `spread` shades by its fraction, and the border draws over it.
    #[test]
    fn an_inset_shadow_darkens_inside_the_edge_and_stays_in_the_shape() {
        let white = r##"background = "#FFFFFFFF""##;
        let ink = |px: (u8, u8, u8, u8)| px.0;
        let Some(px) = paint_effect_at(
            &format!("{white}, radius = 12, shadows = {{ {{ inset = true, spread = 4 }} }}"),
            &[(18, 32), (32, 18), (32, 32), (14, 32), (17, 17), (21, 21)],
        ) else {
            return;
        };
        assert!(ink(px[0]) < 8 && ink(px[1]) < 8, "the band is dark: {px:?}");
        assert!(near(px[2], (255, 255, 255)), "the centre is untouched: {px:?}");
        assert!(near(px[3], (255, 255, 255)), "outside the box is untouched: {px:?}");
        assert!(near(px[4], (255, 255, 255)), "outside the round corner is untouched: {px:?}");
        assert!(ink(px[5]) < 8, "inside the arc is dark: {px:?}");

        let Some(px) = paint_effect_at(
            &format!("{white}, shadows = {{ {{ inset = true, offset = {{ y = 6 }} }} }}"),
            &[(32, 19), (32, 24), (32, 45), (18, 32)],
        ) else {
            return;
        };
        assert!(ink(px[0]) < 8, "an offset down opens the top: {px:?}");
        assert!(near(px[1], (255, 255, 255)) && near(px[2], (255, 255, 255)), "and clears the rest: {px:?}");
        assert!(near(px[3], (255, 255, 255)), "{px:?}");

        let at = |spread: &str| {
            let shadows =
                format!("{white}, shadows = {{ {{ inset = true, spread = {spread}, color = \"#000000\" }} }}");
            paint_effect_at(&shadows, &[(32, 16), (32, 17)]).map(|px| (ink(px[0]), ink(px[1])))
        };
        let (Some(half), Some(shrunk)) = (at("0.5"), at("-0.75")) else { return };
        assert!((90..170).contains(&half.0) && half.1 > 250, "half a pixel of band shades half: {half:?}");
        assert!(shrunk.0 > 250, "a hole grown past the box shades nothing: {shrunk:?}");

        let bordered = format!(
            "{white}, border_width = 2, border_color = \"#FF0000FF\", shadows = {{ {{ inset = true, spread = 6 }} }}"
        );
        let Some(px) = paint_effect_at(&bordered, &[(17, 32), (20, 32), (32, 32)]) else { return };
        assert!(near(px[0], (255, 0, 0)), "the border is over the shadow: {px:?}");
        assert!(ink(px[1]) < 8 && near(px[2], (255, 255, 255)), "{px:?}");
    }

    /// ADR-0334. The colour filters recolour the straight sRGB colour, as CSS's do, in the order
    /// saturate, brightness, contrast: `(192, 96, 64)` through CSS's own matrices.
    #[test]
    fn a_content_colour_filter_recolours_the_straight_colour_in_order() {
        for (effect, background, want) in [
            ("saturate = 2", "#C06040FF", (255, 78, 14)),
            // Straight, then over white: a premultiplied filter would darken the translucent box.
            ("saturate = 2", "#C0604080", (255, 166, 134)),
            ("saturate = 2, brightness = 0.5", "#C06040FF", (128, 39, 7)),
            ("contrast = 0.5", "#C06040FF", (160, 112, 96)),
            ("saturate = 1", "#C06040FF", (192, 96, 64)),
        ] {
            let src = format!(r##"background = "{background}", effect = {{ {effect} }}"##);
            let Some(px) = paint_effect_at(&src, &[(32, 32)]) else { return };
            assert!(near(px[0], want), "{effect} on {background}: {px:?}");
        }
    }

    /// ADR-0334. A backdrop colour filter recolours what the glass covers at blur 0, through a
    /// blur one pass wide and through a stretched one, and leaves the ground outside it alone.
    #[test]
    fn a_backdrop_colour_filter_recolours_the_ground_under_the_glass() {
        for blur in ["", "blur = 2,", "blur = 16,"] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 32, background = "#C06040FF",
                    child = rect {{ width = 32, height = 32, effect = {{ backdrop = {{ {blur} saturate = 2 }} }} }} }}"##
            );
            let Some(px) = paint_with_gl(&src, (64, 32), &[(16, 16), (48, 16)]) else { return };
            assert!(near(px[0], (255, 78, 14)), "under the glass, `{blur}`: {px:?}");
            assert!(near(px[1], (192, 96, 64)), "beside it, `{blur}`: {px:?}");
        }
    }

    /// A blended background layer, node and shadow layer each blend with the ground under them, by
    /// the W3C formulas: `#808080` multiplies `(192, 96, 64)` darker and screens it lighter.
    #[test]
    fn a_blend_mode_composites_onto_the_ground_under_it() {
        let ground = |child: &str| {
            format!(
                r##"return panel {{ id = "bar", width = 64, height = 64, background = "#C06040FF", padding = 16,
                    child = {child} }}"##
            )
        };
        for (blend, want) in [
            ("normal", (128, 128, 128)),
            ("multiply", (96, 48, 32)),
            ("screen", (224, 176, 160)),
            ("luminosity", (199, 103, 71)),
            ("plus_lighter", (255, 224, 192)),
            ("plus_darker", (65, 0, 0)),
        ] {
            for child in [
                format!(
                    r##"rect {{ width = 32, height = 32, background = {{ {{ fill = "#808080", blend = "{blend}" }} }} }}"##
                ),
                format!(r##"rect {{ width = 32, height = 32, background = "#808080", blend = "{blend}" }}"##),
            ] {
                let Some(px) = paint_with_gl(&ground(&child), (64, 64), &[(32, 32), (8, 8)]) else { return };
                assert!(near(px[0], want) && near(px[1], (192, 96, 64)), "{child}: {px:?}");
            }
        }
        // A blended layer over a normal one blends with it alone; the shadow multiplies the ground.
        let child = r##"rect { width = 32, height = 16, background = { { fill = "#808080", blend = "multiply" }, "#FF0000" },
            shadows = { { color = "#808080", offset = { y = 16 }, blend = "multiply" } } }"##;
        let Some(px) = paint_with_gl(&ground(child), (64, 64), &[(32, 24), (32, 40)]) else { return };
        assert!(near(px[0], (128, 0, 0)) && near(px[1], (96, 48, 32)), "{px:?}");
    }

    /// `effect.shader` with `input = "backdrop"` reads what the surface painted under the node,
    /// `padding` past its box, and the filtered copy as `u_input_blurred`; its output replaces the
    /// ground before the node.
    #[test]
    fn a_backdrop_shader_reads_the_ground_under_the_node() {
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, body: &str, keys: &str, input: &str| {
            let frag = dir.path().join(name);
            std::fs::write(&frag, format!("void main() {{ fragColor = {body}; }}")).unwrap();
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 32, background = {{ gradient = "linear", angle = 90,
                    stops = {{ {{ 0, "#FF0000" }}, {{ 0.5, "#FF0000" }}, {{ 0.5, "#00FF00" }}, {{ 1, "#00FF00" }} }} }},
                    child = rect {{ width = 32, height = 32, effect = {{ {keys} shader = {{ source = "{}", input = "{input}",
                    padding = 32 }} }} }} }}"##,
                frag.display()
            );
            paint_with_gl(&src, (64, 32), &[(16, 16), (48, 16)])
        };
        // With no desktop capture coming, `"desktop"` reads the surface's own pixels, as `"backdrop"` does.
        for input in ["backdrop", "desktop"] {
            let Some(px) = run("swap.frag", "vec4(mantle_input(v_uv).bgr, 1.0)", "", input) else { return };
            assert!(
                near(px[0], (0, 0, 255)) && near(px[1], (0, 255, 0)),
                "{input}: the red under the box, swizzled: {px:?}"
            );
        }
        let Some(px) = run("bend.frag", "mantle_input(v_uv + vec2(1.0, 0.0))", "", "backdrop") else { return };
        assert!(near(px[0], (0, 255, 0)), "a box's width to the right, inside the padding: {px:?}");
        let Some(px) = run("grey.frag", "mantle_input_blurred(v_uv)", "backdrop = { saturate = 0 },", "backdrop")
        else {
            return;
        };
        assert!(near(px[0], (54, 54, 54)), "the filtered copy: {px:?}");
    }

    /// A desktop shader's output is presented as itself, held to 88% (224 of 255) so the next capture
    /// can unmix it, except where it shows the capture: returning the input, or nothing, leaves the
    /// surface clear there (a stale opaque copy of the desktop would freeze).
    #[test]
    fn a_desktop_shader_presents_only_what_differs_from_the_desktop() {
        use crate::image::capture::PendingFrame;
        use crate::layout::node::CaptureTarget;
        let dir = tempfile::tempdir().unwrap();
        let Some((instance, mut painter)) = test_painter(64, 32) else { return };
        let gl = test_gl(&instance);
        let mut stage = shader::ShaderStage::default();
        let frosted = "backdrop = { blur = 4 },";
        // The capture is grey (100) over black, top then bottom: a half that differs and one that does not.
        let grey = |level: u32| format!("vec4(vec3({level}.0 / 255.0), 1.0)");
        // `unknown`: a capture with alpha 0 everywhere. `red`: the red expected at the top, if checked.
        let cases = [
            ("", "mantle_input(v_uv)".to_string(), [0, 0], false, None),
            ("", "vec4(0.0)".to_string(), [0, 0], false, None),
            ("", "vec4(1.0)".to_string(), [224, 224], false, None),
            ("", grey(100), [0, 224], false, None),
            ("", grey(101), [0, 224], false, None),
            ("", grey(102), [224, 224], false, None),
            ("", "vec4(0.5, 0.0, 0.0, 0.5)".to_string(), [128, 128], false, Some(128)),
            ("", "vec4(1.0)".to_string(), [224, 224], true, None),
            (frosted, "mantle_input_blurred(v_uv)".to_string(), [0, 0], false, None),
            // Opaque: a frost that missed the capture under it would be black, not the desktop.
            (frosted, "vec4(mantle_input_blurred(v_uv).rgb, 1.0)".to_string(), [0, 0], false, None),
        ];
        for (keys, body, [top, bottom], unknown, red) in cases {
            let frag = dir.path().join("s.frag");
            std::fs::write(&frag, format!("void main() {{ fragColor = {body}; }}")).unwrap();
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 32, child = rect {{ width = 32, height = 32,
                    effect = {{ {keys} shader = {{ source = "{}", input = "desktop" }} }} }} }}"##,
                frag.display()
            );
            let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 32.0 });
            let list = build(&root, 1.0, None);
            let mut reads = Vec::new();
            list.desktop_reads(PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 32 }, &mut reads);
            let node = reads[0].0;
            let mut captures = CaptureCache::default();
            captures.set_target(node, CaptureTarget::Output("DP-1".into()));
            let pixels = if unknown {
                [0; 4].repeat(32 * 32)
            } else {
                [[100, 100, 100, 255].repeat(32 * 16), [0, 0, 0, 255].repeat(32 * 16)].concat()
            };
            captures.stage(node, PendingFrame { width: 32, height: 32, pixels });
            let (images, shaders) = (&mut ImageCache::new(), Some(Shaders { gl: &gl, stage: &mut stage }));
            let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 32 };
            let _ = execute("t", &mut painter, images, &mut captures, &list, 1.0, (64.0, 32.0), &[whole], shaders);
            for (y, alpha) in [(4, top), (28, bottom)] {
                let px = pixel_at(painter.canvas_mut(), 16, y);
                assert!(px.3.abs_diff(alpha) <= 1, "{body} at {y}: {px:?}");
            }
            if let Some(red) = red {
                assert!(
                    pixel_at(painter.canvas_mut(), 16, 4).0.abs_diff(red) <= 2,
                    "{body}: the tint keeps its colour"
                );
            }
        }
    }

    /// Both `shadows` layers paint, the first over the second where they overlap, on the gradient
    /// path and the layer path alike.
    #[test]
    fn every_shadow_layer_paints_and_the_first_is_on_top() {
        let layers = r##"shadows = { { color = "#0000FFFF", offset = { y = 16 } }, { color = "#00FF00FF", offset = { y = 32 } } }"##;
        for body in [r##"background = "#FF0000FF""##, r##"background = "#FF0000FE", shadow_mode = "content""##] {
            let points = [(32, 32), (32, 56), (32, 72), (32, 88)];
            let Some(px) = paint_effect_at(&format!("{body}, {layers}"), &points) else { return };
            assert!(near(px[0], (255, 0, 0)), "{body}: the box over both: {px:?}");
            assert!(near(px[1], (0, 0, 255)), "{body}: the first over the second: {px:?}");
            assert!(near(px[2], (0, 255, 0)), "{body}: the second past the first: {px:?}");
            assert!(near(px[3], (255, 255, 255)), "{body}: {px:?}");
        }
    }

    /// A radius past half the box is a circle, and its shadow is that circle's, not nothing.
    #[test]
    fn a_circle_past_its_half_radius_still_casts_a_shadow() {
        let effect = r##"background = "#FF0000FF", radius = 999, shadows = { { offset = { y = 16 } } }"##;
        let Some(px) = paint_effect(effect) else { return };
        assert!(near(px[5], (0, 0, 0)), "the circle's shadow below it: {px:?}");
    }

    /// A shadow box with no area draws nothing, as CSS's does: a closed drawer's, or one its negative
    /// spread closes.
    #[test]
    fn a_shadow_with_no_area_paints_nothing() {
        let column: Vec<(usize, usize)> = (0..64).map(|y| (32, y)).collect();
        for (height, shadow) in [(0, "blur = 8"), (0, "blur = 8, spread = 4"), (8, "blur = 8, spread = -4")] {
            let at = |shadows: &str| {
                let src = format!(
                    r##"return panel {{ id = "bar", width = 64, height = 64, background = "#FFFFFFFF", padding = 16,
                        child = rect {{ width = 32, height = {height}, background = "#FF0000FF", {shadows} }} }}"##
                );
                paint_with_gl(&src, (64, 64), &column)
            };
            let Some(plain) = at("") else { return };
            assert_eq!(at(&format!("shadows = {{ {{ {shadow} }} }}")), Some(plain), "{shadow}");
        }
    }

    /// An inset shadow whose spread closes its hole shades the whole padding box, as CSS's does.
    #[test]
    fn an_inset_shadow_that_closes_its_hole_fills_the_box() {
        let row: Vec<(usize, usize)> = (18..46).map(|x| (x, 32)).collect();
        let body =
            r##"background = "#FF0000FF", shadows = { { inset = true, blur = 4, spread = 16, offset = { x = 4 } } }"##;
        let Some(px) = paint_effect_at(body, &row) else { return };
        assert!(px.iter().all(|&p| near(p, (0, 0, 0))), "{px:?}");
    }

    /// CSS spreads a point into a box, which makes a glow dot of a zero-size one.
    #[test]
    fn a_spread_shadow_grows_out_of_a_zero_size_box() {
        for background in ["", r##"background = "#FF0000FF","##] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 64, background = "#FFFFFFFF", padding = 32,
                    child = rect {{ width = 0, height = 0, {background} shadows = {{ {{ spread = 10, offset = {{ x = 4 }} }} }} }} }}"##
            );
            let points = [(36, 32), (28, 24), (44, 40), (23, 32), (49, 32), (36, 19)];
            let Some(px) = paint_with_gl(&src, (64, 64), &points) else { return };
            assert!(px[..3].iter().all(|&p| near(p, (0, 0, 0))), "26..46 x 22..42 is solid: {px:?}");
            assert!(px[3..].iter().all(|&p| near(p, (255, 255, 255))), "and nothing past it: {px:?}");
        }
    }

    /// ADR-0254: `effect.blur` spreads the box past its edge, premultiplied: a red edge fades to
    /// pink over white, never through a dark fringe.
    #[test]
    fn an_effect_blur_spreads_the_box_past_its_edge_without_darkening_it() {
        let Some(px) = paint_effect(r##"background = "#FF0000FF", effect = { blur = 4 }"##) else { return };
        assert!(near(px[2], (255, 0, 0)), "the middle stays red: {px:?}");
        assert!(px[4].1 > 30 && px[4].1 < 240, "2px past the edge is pink: {px:?}");
        assert!(near(px[7], (255, 255, 255)), "and 3 sigma past it is white: {px:?}");
        assert!(px.iter().all(|p| p.0 >= 250), "no pixel darkens: {px:?}");
    }

    /// ADR-0260. A translucent box's shadow stops at its edge: the body shows the ground, not the
    /// shadow, and past the edge it is the opaque box's shadow, pixel for pixel.
    #[test]
    fn a_box_shadow_is_knocked_out_under_a_translucent_box() {
        let shadow = r##"shadows = { { offset = { y = 16 }, blur = 8 } }"##;
        let column: Vec<(usize, usize)> = (50..80).map(|y| (32, y)).collect();
        let Some(opaque) = paint_effect_at(&format!(r##"background = "#FF0000FF", {shadow}"##), &column) else {
            return;
        };
        let Some(glass) = paint_effect_at(&format!(r##"background = "#FF000080", {shadow}"##), &column) else { return };
        assert_eq!(glass, opaque, "the shadow outside the box");
        let Some(px) = paint_effect(r##"background = "#FF000080", shadows = { { offset = { y = 16 } } }"##) else {
            return;
        };
        assert!(near(px[3], (255, 127, 127)), "the box alone over its shadow: {px:?}");
        assert!(near(px[5], (0, 0, 0)), "the shadow at full strength: {px:?}");
    }

    /// Twelve alternating white and black stops, `stops` for a linear gradient `background`.
    const STRIPES: &str = r##"local stops = {}
        for i = 0, 11 do
            local colour = i % 2 == 0 and "#FFFFFFFF" or "#000000FF"
            stops[#stops + 1] = { i / 12, colour }
            stops[#stops + 1] = { (i + 1) / 12, colour }
        end
        "##;

    /// ADR-0260. Inside its edge a box shadow changes no pixel: not the label's, not a frosted
    /// body's, whose blur reads the ground before its own shadow is drawn.
    #[test]
    fn a_box_shadow_leaves_a_frosted_labelled_pill_as_it_was() {
        let src = |shadow: &str| {
            format!(
                r##"{STRIPES} return panel {{ id = "bar", width = 96, height = 48, child = rect {{ width = "fill", height = "fill",
                    background = {{ gradient = "linear", angle = 90, stops = stops }}, padding = 8,
                    children = {{ rect {{ width = 80, height = 32, radius = 16, effect = {{ backdrop = {{ blur = 4 }} }},
                        background = "#FFFFFF33", padding = 8, {shadow}
                        children = {{ text {{ content = "hi", foreground = "#FF0000FF" }} }} }} }} }} }}"##
            )
        };
        // The pill is 8..88 x 8..40, rounded 16; a pixel's inset from its arc.
        let inside = |x: usize, y: usize| {
            let (dx, dy) = ((x as f32 + 0.5 - 48.0).abs() - 24.0, (y as f32 + 0.5 - 24.0).abs());
            dx.max(0.0).hypot(dy) <= 14.5
        };
        let body: Vec<(usize, usize)> =
            (8..88).flat_map(|x| (8..40).map(move |y| (x, y))).filter(|&(x, y)| inside(x, y)).collect();
        let Some(plain) = paint_with_gl(&src(""), (96, 48), &body) else { return };
        let Some(boxed) = paint_with_gl(&src("shadows = { { blur = 8, offset = { y = 4 } } },"), (96, 48), &body)
        else {
            return;
        };
        assert!(plain == boxed, "the body unchanged by its box shadow");
        let content = src(r#"shadows = { { blur = 8, offset = { y = 4 } } }, shadow_mode = "content","#);
        let Some(cast) = paint_with_gl(&content, (96, 48), &body) else { return };
        assert!(cast != plain, "a content shadow shows through the glass");
    }

    /// ADR-0260. A scoop's box shadow is its silhouette: its own notches show the shadow under
    /// them, the shadow's notches stay clear, and the body is knocked out.
    #[test]
    fn a_scooped_box_shadow_is_its_silhouette_knocked_out() {
        let effect =
            r##"background = "#FF000080", radius = 12, corner_shape = "scoop", shadows = { { offset = { y = 16 } } }"##;
        let strip: Vec<(usize, usize)> = (18..31).map(|y| (32, y)).collect();
        let Some(px) = paint_effect_at(effect, &[&[(32, 40), (32, 56), (17, 46), (17, 63)], &strip[..]].concat())
        else {
            return;
        };
        assert!(near(px[0], (255, 127, 127)), "the body over no shadow: {px:?}");
        assert!(px[4..].iter().all(|&p| near(p, (255, 127, 127))), "none above the cast either: {px:?}");
        assert!(near(px[1], (0, 0, 0)), "the shadow below: {px:?}");
        assert!(near(px[2], (0, 0, 0)), "the box's notch shows the shadow: {px:?}");
        assert!(near(px[3], (255, 255, 255)), "the shadow's own notch is clear: {px:?}");
    }

    /// ADR-0258. An unchanged layer composites what it last finished, per surface. It stays kept
    /// while its surface's list holds it, however long the region skips it, and goes on the first
    /// paint that no longer holds it. One drawing a texture or a glass is never kept: either can
    /// change under its list.
    #[test]
    fn an_unchanged_layer_composites_what_it_last_finished() {
        let Some((instance, mut painter)) = test_painter(96, 64) else { return };
        let list = |child: &str| {
            surface_96x64(&format!(
                r##"return panel {{ id = "bar", width = 96, height = 64, padding = 16, child = {child} }}"##
            ))
        };
        let (gl, mut stage) = (test_gl(&instance), shader::ShaderStage::default());
        let mut paint = |painter: &mut TextPainter, surface: &str, list: &DisplayList, region: PhysicalRect| {
            let (images, captures) = (&mut ImageCache::new(), &mut CaptureCache::default());
            let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
            let _ = execute(surface, painter, images, captures, list, 1.0, (96.0, 64.0), &[region], shaders);
        };
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 96, y1: 64 };
        let blurred = list(r##"rect { width = 32, height = 32, background = "#FF0000FF", effect = { blur = 2 } }"##);
        let red = list(r##"rect { width = 32, height = 32, background = "#FF0000FE", effect = { blur = 2 } }"##);
        let layer = blurred.commands.last().unwrap();
        paint(&mut painter, "a", &blurred, whole);
        paint(&mut painter, "b", &red, whole);
        let ((_, content), ..) = painter.layer("a", layer).expect("a layer with no texture is kept");
        assert!(painter.layer("b", red.commands.last().unwrap()).is_some(), "the other surface's, in the same place");
        // Only a composite of the kept image could show this.
        let canvas = painter.canvas_mut();
        canvas.set_render_target(RenderTarget::Image(content));
        let (width, height) = ((layer.clip.x1 - layer.clip.x0) as u32, (layer.clip.y1 - layer.clip.y0) as u32);
        canvas.clear_rect(0, 0, width, height, Color::rgbaf(0.0, 0.0, 1.0, 1.0));
        canvas.set_render_target(RenderTarget::Screen);
        paint(&mut painter, "a", &blurred, whole);
        assert_eq!(pixel_at(painter.canvas_mut(), 20, 20), (0, 0, 255, 255));

        let corner = PhysicalRect { x0: 90, y0: 0, x1: 96, y1: 4 };
        for _ in 0..=crate::text::atlas::LAYER_PAINTS {
            paint(&mut painter, "a", &blurred, corner);
        }
        assert!(painter.layer("a", layer).is_some(), "held by its list while the region skips it");
        paint(&mut painter, "a", &DisplayList::default(), whole);
        assert!(painter.layer("a", layer).is_none(), "gone once its list drops it");

        let textured = list(r#"image { source = "/nonexistent.png", width = 32, height = 32, effect = { blur = 2 } }"#);
        paint(&mut painter, "a", &textured, whole);
        assert!(painter.layer("a", textured.commands.last().unwrap()).is_none());

        // A glass inside reads what is under it, which the layer's command does not name (ADR-0256).
        let glass = list(
            r#"rect { width = 32, height = 32, effect = { blur = 2 }, children = { rect { width = 16, height = 16, effect = { backdrop = { blur = 2 } } } } }"#,
        );
        paint(&mut painter, "a", &glass, whole);
        assert!(painter.layer("a", glass.commands.last().unwrap()).is_none(), "{glass:?}");
    }

    /// ADR-0256. Eight-pixel stripes under a frosted pill blur to grey inside the pill only. The
    /// pill's border and child draw sharp over it, and the corner outside its arc keeps the stripe.
    /// Translucent stripes are replaced by their blur, not shown through it.
    #[test]
    fn an_effect_backdrop_frosts_the_stripes_under_a_pill_and_nothing_else() {
        let src = &(STRIPES.to_owned()
            + r##"return panel { id = "bar", width = 96, height = 48, child = rect { width = "fill", height = "fill",
                background = { gradient = "linear", angle = 90, stops = stops }, padding = 8,
                children = { rect { width = 80, height = 32, radius = 16, effect = { backdrop = { blur = 4 } },
                    border_width = 2, border_color = "#00FF00FF", children = {
                        rect { width = 4, height = 4, margin = { left = 38, top = 14 }, background = "#FF0000FF" } } } } } }"##);
        let row: Vec<(usize, usize)> = (24..72).map(|x| (x, 30)).collect();
        let fixed = [(4, 24), (12, 4), (44, 44), (10, 10), (48, 9), (48, 24)];
        let points = [&row[..], &fixed].concat();
        let translucent = src.replace("#FFFFFFFF", "#FFFFFF80").replace("#000000FF", "#00000000");
        for (src, grey, (white, black)) in [
            (src, 60..=196, ((255, 255, 255, 255), (0, 0, 0, 255))),
            (&translucent, 30..=100, ((128, 128, 128, 128), (0, 0, 0, 0))),
        ] {
            let Some(px) = paint_with_gl(src, (96, 48), &points) else { return };
            let (row, fixed) = px.split_at(row.len());
            assert!(row.iter().all(|p| grey.contains(&p.0) && p.0 == p.2), "inside the pill is grey: {row:?}");
            assert_eq!(fixed[..4], [white, black, black, black], "outside");
            assert_eq!(fixed[4], (0, 255, 0, 255), "the border is sharp");
            assert_eq!(fixed[5], (255, 0, 0, 255), "and so is the child");
        }
    }

    /// ADR-0256. A frosted node fading in crosses from its backdrop to the blur, never through the
    /// surface's transparency, and a box at the surface's edge does not blur in the void past it.
    #[test]
    fn a_fading_backdrop_keeps_an_opaque_ground_opaque_up_to_the_surfaces_edge() {
        let src = r##"return panel { id = "bar", width = 64, height = 32, background = "#FF0000FF",
            child = rect { width = "fill", height = "fill", effect = { backdrop = { blur = 4 } }, opacity = 0.5 } }"##;
        let Some(px) = paint_with_gl(src, (64, 32), &[(32, 16), (0, 0), (63, 31)]) else { return };
        assert_eq!(px, [(255, 0, 0, 255); 3]);
    }

    /// ADR-0256. A backdrop split red and blue along the diagonal x + y = 52 across a frosted pill
    /// reads red above it and blue below, blended only across it: the region is read where the pill
    /// is, the right way up and round, on the screen, in a rounded clip's or a mask's offscreen,
    /// from under the node's own layer, and through a transform. The pill sits off its targets'
    /// vertical centres, so an unflipped read lands elsewhere.
    #[test]
    fn a_backdrop_is_read_where_the_box_is_in_every_target() {
        let opaque_mask = r##"mask = { gradient = "linear", stops = { { 0, "#FFFFFFFF" }, { 1, "#FFFFFFFF" } } },"##;
        for (wrapper, blur, pill) in [
            ("", "", ""),
            (r#"radius = 4, clip = "rounded","#, "", ""),
            (opaque_mask, "", ""),
            ("", "blur = 1,", r##"border_width = 1, border_color = "#00FF00FF""##),
            ("translate = { x = 4, y = -4 },", "", ""),
            ("", "", "rotate = 180"),
        ] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 96, height = 96, padding = 8, child = rect {{
                    width = 80, height = 64, {wrapper} children = {{ rect {{ width = "fill", height = "fill",
                        padding = {{ left = 8 }}, background = {{ gradient = "linear", angle = 135, stops = {{ {{ 0, "#FF0000FF" }},
                            {{ 0.25, "#FF0000FF" }}, {{ 0.25, "#0000FFFF" }}, {{ 1, "#0000FFFF" }} }} }},
                        children = {{ rect {{ width = 64, height = 32, radius = 16, effect = {{ {blur} backdrop = {{ blur = 2 }} }}, {pill} }} }} }} }} }} }}"##
            );
            let points = [(26, 14), (30, 22), (26, 26), (56, 28), (13, 12)];
            let Some(px) = paint_with_gl(&src, (96, 96), &points) else { return };
            let case = format!("wrapper {{ {wrapper} }}, effect {{ {blur} }}, pill {{ {pill} }}: {px:?}");
            assert!(px[0].0 > 240 && px[0].2 < 15, "red above the split, {case}");
            assert!(px[3].2 > 240 && px[3].0 < 15, "blue below it, {case}");
            assert!(px[1..3].iter().all(|p| (40..=215).contains(&p.0) && (40..=215).contains(&p.2)), "blended, {case}");
            assert_eq!(px[4], (255, 0, 0, 255), "sharp outside the pill, {case}");
        }
    }

    /// ADR-0262. The engine's blur, run at a fraction of the size from sigma 8, stays within
    /// 3 of 255 of the reference Gaussian: femtovg's up to sigma 8, its own at full size past it.
    /// 250 is no multiple of the factors, so the halvings read past an odd edge. ADR-0370: the same
    /// blur in pooled textures of 256, their slack painted green, matches it bit for bit.
    #[test]
    fn the_engines_blur_matches_the_reference_gaussian() {
        let Some((instance, mut painter)) = test_painter(250, 250) else { return };
        let gl = test_gl(&instance);
        let mut stage = shader::ShaderStage::default();
        let (images, captures) = (&mut ImageCache::new(), &mut CaptureCache::default());
        let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
        let (drawn, split) = (Vec::new(), RepaintSplit::default());
        let mut walk = Walk { images, captures, scale: 1.0, scratch: Vec::new(), drawn, shaders, split, surface: "t" };
        let size = (250, 250);
        // A 64px red square striped blue every 8px, in the middle of a transparent target, past
        // which a pooled texture is green.
        let mut source = |snug| {
            let source = scratch(&mut painter, &mut walk, size, snug).unwrap();
            let canvas = painter.canvas_mut();
            canvas.set_render_target(RenderTarget::Image(source));
            canvas.clear_rect(0, 0, 256, 256, Color::rgbaf(0.0, 1.0, 0.0, 1.0));
            canvas.clear_rect(0, 0, 250, 250, Color::rgbaf(0.0, 0.0, 0.0, 0.0));
            let colour = |r, b| Fill::Color(Rgba { r, g: 0.0, b, a: 1.0 });
            let square = LogicalRect { x: 96.0, y: 96.0, width: 64.0, height: 64.0 };
            fill_rect(canvas, square, &Radii::default(), &colour(1.0, 0.0));
            for x in (96..160).step_by(8) {
                let stripe = LogicalRect { x: x as f32, y: 96.0, width: 4.0, height: 64.0 };
                fill_rect(canvas, stripe, &Radii::default(), &colour(0.0, 1.0));
            }
            canvas.set_render_target(RenderTarget::Screen);
            source
        };
        let (source, pooled) = (source(true), source(false));
        assert_eq!(painter.canvas_mut().image_size(pooled).unwrap(), (256, 256));
        let read = |painter: &mut TextPainter, image: ImageId| {
            let canvas = painter.canvas_mut();
            canvas.clear_rect(0, 0, 250, 250, Color::rgbaf(0.0, 0.0, 0.0, 0.0));
            fill_pooled(canvas, image, size);
            flush(canvas);
            canvas.screenshot().expect("screenshot reads back the pbuffer")
        };
        let full = clip_rect(0, 0, size);
        for sigma in [2.0, 6.0, 8.0, 16.0, 32.0] {
            let tone = node::Tone::default();
            let engine =
                blurred(&mut painter, &mut walk, source, (full, full), (sigma, tone), true, false, true).unwrap();
            let engine = read(&mut painter, engine);
            let in_pool =
                blurred(&mut painter, &mut walk, pooled, (full, full), (sigma, tone), false, true, true).unwrap();
            assert!(read(&mut painter, in_pool).buf() == engine.buf(), "sigma {sigma}: the slack reached the blur");
            let reference = scratch(&mut painter, &mut walk, size, true).unwrap();
            if sigma <= 8.0 {
                painter.canvas_mut().filter_image(reference, femtovg::ImageFilter::GaussianBlur { sigma }, source);
            } else {
                assert!(gaussian(
                    &mut painter,
                    &mut walk,
                    source,
                    reference,
                    (full, full),
                    (sigma, node::Tone::default()),
                    1,
                    false,
                    true,
                ));
            }
            let reference = read(&mut painter, reference);
            let diffs = engine
                .buf()
                .iter()
                .zip(reference.buf())
                .flat_map(|(a, b)| [a.r.abs_diff(b.r), a.g.abs_diff(b.g), a.b.abs_diff(b.b), a.a.abs_diff(b.a)]);
            let (worst, squares) = diffs.fold((0, 0.0), |(worst, sum), d| (worst.max(d), sum + f64::from(d).powi(2)));
            let psnr = 10.0 * (255.0_f64.powi(2) / (squares / (250.0 * 250.0 * 4.0))).log10();
            assert!(worst <= 3 && psnr >= 53.0, "sigma {sigma}: worst {worst}, PSNR {psnr:.1} dB");
        }
    }

    /// A gone surface's layers and the pooled offscreens are deleted at release, not aged out by paints that never come; another surface's layers stay.
    #[test]
    fn releasing_a_surface_deletes_its_layers_and_the_pool() {
        let Some((instance, mut painter)) = test_painter(8, 8) else { return };
        let src = r##"return panel { id = "bar", width = 96, height = 64, background = "#FF0000FF" }"##;
        let command = surface_96x64(src).commands[0].clone();
        let mut image =
            || painter.canvas_mut().create_image_empty(1, 1, PixelFormat::Rgba8, ImageFlags::empty()).unwrap();
        let (gone, other, small) = (image(), image(), image());
        let big = painter.allocate_scratch((8, 8)).expect("a scratch target");
        let framebuffer = painter.scratch_framebuffer(big).expect("its framebuffer");
        painter.keep_layer("lock", &command, (Vec::new(), gone), true, (1, 1));
        painter.keep_layer("bar", &command, (Vec::new(), other), true, (1, 1));
        painter.recycle_scratch("lock", [(big, (8, 8))]);
        painter.recycle_scratch("bar", [(small, (8, 8))]);
        painter.release_surface("lock");
        assert!(painter.layer("lock", &command).is_none());
        assert!(painter.layer("bar", &command).is_some());
        assert!(painter.take_scratch("lock", (8, 8)).is_none());
        assert!(painter.take_scratch("bar", (8, 8)).is_some(), "another surface's pooled size stays");
        // SAFETY: `init_headless_egl` made this context current on this thread.
        assert!(!unsafe { glow::HasContext::is_framebuffer(&test_gl(&instance), framebuffer) }, "its framebuffer too");
    }

    /// A 32px box at (16, 16) on a white 64x96 panel with `effect.shader` running `frag`, read at
    /// `points`. `body` holds the box's own keys.
    fn paint_shader(frag: &str, body: &str, points: &[(usize, usize)]) -> Option<Vec<(u8, u8, u8, u8)>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("effect.frag");
        std::fs::write(&path, frag).unwrap();
        paint_effect_at(&format!(r#"effect = {{ shader = {{ source = "{}" }} }}, {body}"#, path.display()), points)
    }

    /// ADR-0336. The program reads the subtree and its output replaces it: an inversion turns a
    /// red box cyan and the ground around it stays, and a pass-through keeps a two-colour box the
    /// way up it was drawn.
    #[test]
    fn an_effect_shader_replaces_the_subtree_with_its_output() {
        let invert = "void main() { vec4 c = mantle_input(v_uv); fragColor = vec4(vec3(c.a) - c.rgb, c.a); }";
        let Some(px) = paint_shader(invert, r##"background = "#FF0000FF""##, &[(32, 32), (8, 8)]) else { return };
        assert!(near(px[0], (0, 255, 255)), "inverted: {px:?}");
        assert!(near(px[1], (255, 255, 255)), "outside the box: {px:?}");

        let same = "void main() { fragColor = mantle_input(v_uv); }";
        let halves = r##"children = { column { children = {
            rect { width = 32, height = 16, background = "#FF0000FF" },
            rect { width = 32, height = 16, background = "#0000FFFF" } } } }"##;
        let Some(px) = paint_shader(same, halves, &[(32, 20), (32, 44)]) else { return };
        assert!(near(px[0], (255, 0, 0)) && near(px[1], (0, 0, 255)), "top red, bottom blue: {px:?}");
    }

    /// A program draws in its `padding` and no further, so its blur has room to fade out; a child or a
    /// ring past the padding still goes through it.
    #[test]
    fn a_shaders_output_stops_at_its_padding_before_the_blur() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fill.frag");
        std::fs::write(&path, "void main() { fragColor = vec4(1.0, 0.0, 0.0, 1.0); }").unwrap();
        let at = |filter: &str, body: &str, points: &[(usize, usize)]| {
            let shader = format!(r#"shader = {{ source = "{}", padding = 5 }}"#, path.display());
            paint_effect_at(&format!("effect = {{ {filter} {shader} }}, {body}"), points)
        };
        // The box ends at y = 48, its padding at 53, the blur at 59.
        let points = [(32, 32), (32, 48), (32, 58), (32, 60)];
        let Some(px) = at("blur = 2,", "", &points) else { return };
        assert!(near(px[0], (255, 0, 0)) && px[1].1 < 20, "solid in the padding: {px:?}");
        assert!(px[2].1 > 245 && near(px[3], (255, 255, 255)), "faded out at the blur's reach: {px:?}");
        let ring = r##"ring = { width = 8, color = "#0000FFFF" }"##;
        let px = at("", ring, &[(32, 54), (32, 58)]).unwrap();
        assert!(near(px[0], (255, 0, 0)) && near(px[1], (255, 255, 255)), "a ring past the padding: {px:?}");
    }

    /// `mantle_sdf` follows a scoop: outside the box's shape in the cut-away corner, up to the radius.
    #[test]
    fn a_shader_measures_a_scooped_corner() {
        let frag = "void main() { fragColor = vec4(mantle_sdf(v_uv * u_size) / 12.0, 0.0, 0.0, 1.0); }";
        let body = r##"background = "#FFFFFFFF", radius = 12, corner_shape = "scoop""##;
        // Half a pixel in from the corner point both ways is 0.71 px from it, so 11.29 px outside.
        let Some(px) = paint_shader(frag, body, &[(16, 16), (47, 47), (32, 32), (32, 16)]) else { return };
        assert!(px[..2].iter().all(|&p| near(p, (240, 0, 0))), "in the scoop: {px:?}");
        assert!(px[2..].iter().all(|&p| near(p, (0, 0, 0))), "in the shape: {px:?}");

        // Past the corner point the arc's ends are nearest: 17.5 by 5.5 px away, then 5.5 by 7.5.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("far.frag");
        std::fs::write(&path, frag.replace("12.0", "24.0")).unwrap();
        let effect = format!(r#"effect = {{ shader = {{ source = "{}", padding = 12 }} }}, {body}"#, path.display());
        let px = paint_effect_at(&effect, &[(10, 10), (10, 20), (53, 53), (32, 10)]).unwrap();
        for (px, far) in px.iter().zip([195, 99, 195, 58]) {
            assert!(near(*px, (far, 0, 0)), "{far}: {px:?}");
        }
    }

    /// #117. `opacity` fades the program's output, not its input: alpha the program adds over a
    /// transparent subtree is gone at 0 and half there at 0.5, and a red child fades once.
    #[test]
    fn opacity_fades_an_effect_shaders_output_once() {
        let rim = "void main() { vec4 c = mantle_input(v_uv); fragColor = c.a > 0.0 ? c : vec4(0.0, 1.0, 0.0, 1.0); }";
        for (opacity, outline, red) in
            [(0.0, (255, 255, 255), (255, 255, 255)), (0.5, (128, 255, 128), (255, 128, 128))]
        {
            let body = format!(
                r##"opacity = {opacity}, children = {{ rect {{ width = 16, height = 16, background = "#FF0000FF" }} }}"##
            );
            let Some(px) = paint_shader(rim, &body, &[(40, 40), (20, 20)]) else { return };
            assert!(near(px[0], outline) && near(px[1], red), "opacity {opacity}: {px:?}");
        }
    }

    /// ADR-0336. A `params` change or a saved `.frag` repaints the layer instead of compositing the
    /// one kept from the last paint.
    #[test]
    fn a_param_change_or_a_saved_file_replaces_the_kept_layer() {
        let Some((instance, mut painter)) = test_painter(64, 96) else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("effect.frag");
        std::fs::write(&path, "uniform float k; void main() { fragColor = vec4(k, 0.0, 0.0, 1.0); }").unwrap();
        let list = |k: u32| {
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 96, background = "#FFFFFFFF", padding = 16,
                    child = rect {{ width = 32, height = 32, effect = {{ shader = {{ source = "{}",
                    params = {{ k = {k} }} }} }} }} }}"##,
                path.display()
            );
            build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 96.0 }), 1.0, None)
        };
        let (gl, mut stage) = (test_gl(&instance), shader::ShaderStage::default());
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 96 };
        let mut paint = |painter: &mut TextPainter, list: &DisplayList| {
            let (images, captures) = (&mut ImageCache::new(), &mut CaptureCache::default());
            let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
            let _ = execute("a", painter, images, captures, list, 1.0, (64.0, 96.0), &[whole], shaders);
            pixel_at(painter.canvas_mut(), 32, 32)
        };
        let one = list(1);
        assert!(near(paint(&mut painter, &one), (255, 0, 0)));
        let layer = one.commands.iter().find(|cmd| matches!(cmd.draw, Draw::Layer { .. })).unwrap();
        assert!(painter.layer("a", layer).is_some(), "kept after the first paint");
        assert!(near(paint(&mut painter, &one), (255, 0, 0)), "and composited again");
        assert!(near(paint(&mut painter, &list(0)), (0, 0, 0)), "a new param repaints it");
        std::fs::write(&path, "uniform float k; void main() { fragColor = vec4(0.0, 0.0, 1.0 - k, 1.0); }").unwrap();
        assert!(near(paint(&mut painter, &list(0)), (0, 0, 255)), "so does a saved file");
    }

    /// ADR-0430. A layer whose shader samples a file still decoding draws it blank and is not
    /// kept, so the repaint its landing owes shows the picture rather than the kept blank: an
    /// `effect.shader`'s own sampler, a `shader` node under a gradient mask, and one under a blur,
    /// whose unfiltered source is kept only for a tween with every sampler landed.
    #[test]
    fn a_layer_is_kept_only_once_its_samplers_have_landed() {
        let Some((instance, mut painter)) = test_painter(64, 96) else { return };
        let dir = tempfile::tempdir().unwrap();
        let (frag, png) = (dir.path().join("effect.frag"), dir.path().join("blue.png"));
        std::fs::write(&frag, "void main() { fragColor = vec4(texture(tex, v_uv).rgb, 1.0); }").unwrap();
        ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba([0, 0, 255, 255])).save(&png).unwrap();
        let source = format!(r#"source = "{}", images = {{ tex = "{}" }}"#, frag.display(), png.display());
        let list = |body: String| {
            let src = format!(
                r##"return panel {{ id = "bar", width = 64, height = 96, padding = 16,
                    child = rect {{ width = 32, height = 32, {body} }} }}"##
            );
            build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 96.0 }), 1.0, None)
        };
        let node = format!("children = {{ shader {{ width = 32, height = 32, {source} }} }}");
        let blurred = |blur| list(format!("effect = {{ blur = {blur} }}, {node}"));
        let (gl, mut stage) = (test_gl(&instance), shader::ShaderStage::default());
        let captures = &mut CaptureCache::default();
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 96 };
        let mut paint = |painter: &mut TextPainter, images: &mut ImageCache, list: &DisplayList| {
            let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
            let _ = execute("a", painter, images, captures, list, 1.0, (64.0, 96.0), &[whole], shaders);
            pixel_at(painter.canvas_mut(), 32, 32)
        };
        let mask = r##"mask = { gradient = "linear", stops = { { 0, "#FFFFFFFF" }, { 1, "#FFFFFF80" } } }"##;
        for (list, layer) in [
            (list(format!("effect = {{ shader = {{ {source} }} }}")), true),
            (list(format!("{mask}, {node}")), false),
            (blurred(2), true),
        ] {
            let kept = find_draw(&list.commands, &|draw| {
                matches!((draw, layer), (Draw::Layer { .. }, true) | (Draw::Clipped { .. }, false))
            })
            .unwrap();
            let images = &mut ImageCache::new();
            assert!(near(paint(&mut painter, images, &list), (0, 0, 0)), "blank while it decodes: {kept:?}");
            assert!(painter.layer("a", kept).is_none(), "and not kept: {kept:?}");
            crate::image::tests::wait_for(images, |images| list.draws_any_of(&images.poll()));
            assert!(paint(&mut painter, images, &list).2 > 100, "the landing's repaint shows it: {kept:?}");
            assert!(painter.layer("a", kept).is_some(), "kept once landed: {kept:?}");
        }
        assert_eq!(painter.census().2, 1, "the blur's layer, and no source while nothing tweens");
        // The blur tweens with its sampler decoding again: neither layer nor source is kept.
        paint(&mut painter, &mut ImageCache::new(), &blurred(3));
        assert_eq!(painter.census().2, 0);
    }
}
