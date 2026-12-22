//! Sends a built [`DisplayList`] to femtovg: boxes, borders, text, icons, images, rounded clips and
//! transforms.

mod dashed_border;
mod effects;
mod offscreen;
mod shape;
mod vector_path;

use offscreen::{draw_clipped, draw_dashed_border, draw_into, draw_node_mask, pooled_paint, scratch};

use std::time::{Duration, Instant};

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, Color, ImageId, Paint, Path, RenderTarget};

use crate::geometry::{LogicalRect, PhysicalRect};
use crate::image::capture::CaptureCache;
use crate::image::{self, Fit, ImageCache, ImageRequest, Load};
use crate::layout::image_shader;
use crate::layout::node;
use crate::layout::scene::NodeId;
#[cfg(test)]
use crate::layout::scene::ResolvedNode;
use crate::text::atlas::{TextDraw, TextPainter};

#[cfg(test)]
use super::build;
use super::{DisplayList, Draw, DrawCmd};
use effects::{draw_backdrop, draw_layer, paint_inset_shadow, paint_shadow, paint_shape_inset};
use shape::{box_path, paint_box, rebuilt_each_flush};

/// Timing breakdown of what [`execute`] drew.
#[derive(Clone, Copy, Default, Debug)]
pub struct PaintSplit {
    pub text: Duration,
    pub icons: Duration,
    pub boxes: Duration,
    pub paths: Duration,
    pub flush: Duration,
}

/// Test helper that paints a tree through [`build`] and [`execute`] at the caller's scale.
/// The production caller is `wayland::App::paint_surface`.
#[cfg(test)]
pub fn paint_tree(painter: &mut TextPainter, images: &mut ImageCache, root: &ResolvedNode, scale: f32) {
    let canvas = painter.canvas_mut();
    let whole = PhysicalRect { x0: 0, y0: 0, x1: canvas.width() as i32, y1: canvas.height() as i32 };
    // No GL context reaches this harness, so a config shader falls back to the dissolve. A fresh
    // `CaptureCache` is fine here too: no test builds a tree with pixels already staged for one.
    let mut captures = CaptureCache::default();
    let size = (whole.x1 as f32, whole.y1 as f32);
    let _ = execute("test", painter, images, &mut captures, &build(root, scale, None), scale, size, &[whole], None);
}

/// One `image` node's source that this paint found decoded or failed. `layout::scene` moves a
/// node onto a ready source, which is how a `retain` cover ends and a `transition` begins
/// (ADR-0183), and reports both outcomes through `image_status`.
///
/// Reported from the draw rather than inferred from `ImageCache::poll`, because only the draw asks
/// the cache with the node's exact key: a path-keyed cue fires for a failed decode, never fires for
/// an already-cached source, and cannot tell a thumbnail's landing from the full-size image's.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawnImage {
    pub node: NodeId,
    pub source: String,
    pub loaded: image::Loaded,
}

/// The GL context and the compiled config shaders, for the runs that need them (ADR-0184). Absent
/// wherever there is no context to draw with -- a test harness, a paint before a surface has bound
/// one -- and every cross then falls back to the built-in dissolve.
///
/// Built only while `gl` is current on this thread and shared with the canvas being painted: the
/// draws through `stage` are `unsafe` on that, and their SAFETY comments rest on it.
pub struct Shaders<'a> {
    pub gl: &'a glow::Context,
    pub stage: &'a mut image_shader::ShaderStage,
}

/// Everything a paint walk carries besides the commands and the target it is drawing into: the
/// cache it asks for textures, what it has produced so far, and the shaders it may use. Bundled
/// because these are one context threaded whole through a recursion, and passing them apart made
/// `run` and `draw_clipped` a wall of positional arguments.
struct Walk<'a, 'g> {
    images: &'a mut ImageCache,
    captures: &'a mut CaptureCache,
    scale: f32,
    /// Offscreen targets, with their sizes, held until [`execute`] flushes and returns them to
    /// `TextPainter`'s pool.
    scratch: Vec<(ImageId, (usize, usize))>,
    drawn: Vec<DrawnImage>,
    shaders: Option<Shaders<'g>>,
    split: PaintSplit,
    /// Whose kept layers this walk reads and sweeps (ADR-0258).
    surface: &'a str,
}

/// The framebuffer a walk is drawing into and the transform in force there. Both are the screen's
/// until `draw_clipped` opens an offscreen or `Draw::Transformed` sets a matrix, and both are
/// things a shader quad needs that femtovg's own draws get from the canvas (ADR-0184).
#[derive(Clone, Copy)]
struct Frame {
    /// Size of the target, and where its top-left sits in surface coordinates.
    size: (f32, f32),
    origin: (f32, f32),
    transform: Option<node::Affine>,
    /// What this paint redraws, in surface pixels (ADR-0258); nothing outside it is touched.
    region: PhysicalRect,
    /// The alpha fallen-back layers fade this target by (#117), their product (#147).
    fade: f32,
}

/// Executes an already-built list; keeping canvas work separate makes the list comparable and
/// [`build_with_control`](super::build_with_control()) EGL-free. Clears and redraws `regions` alone, each grown by
/// [`DisplayList::repaint_region`] and cut to the target here.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    surface: &str,
    painter: &mut TextPainter,
    images: &mut ImageCache,
    captures: &mut CaptureCache,
    list: &DisplayList,
    scale: f32,
    target_size: (f32, f32),
    regions: &[PhysicalRect],
    shaders: Option<Shaders<'_>>,
) -> (Vec<DrawnImage>, PaintSplit) {
    // Before recording draws, after the previous flush: evicted textures cannot be queued draws.
    images.release_evicted(painter.canvas_mut());
    // Upload before any draw names the texture.
    images.upload_landed(painter.canvas_mut());
    captures.upload_landed(painter.canvas_mut());
    let (scratch, drawn, split) = (Vec::new(), Vec::new(), PaintSplit::default());
    let mut walk = Walk { images, captures, scale, scratch, drawn, shaders, split, surface };
    // Retire stale layers on `surface` before painting so tweening layers reuse their textures on
    // the same frame instead of doubling the pool (#198).
    for (id, size) in painter.prune_surface_layers(surface, |kept| holds(&list.commands, kept)) {
        painter.return_scratch(surface, id, size);
    }
    let (width, height) = target_size;
    for region in regions {
        let region = region.intersect(PhysicalRect { x0: 0, y0: 0, x1: width as i32, y1: height as i32 });
        if region.is_empty() {
            continue;
        }
        let PhysicalRect { x0, y0, x1, y1 } = region;
        // femtovg's stencil fills and strokes assume the buffer starts at zero, and a reused back
        // buffer's stencil is undefined.
        let (x, y, w, h) = (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32);
        painter.canvas_mut().clear_rect(x, y, w, h, Color::rgbaf(0.0, 0.0, 0.0, 0.0));
        let frame = Frame { size: target_size, origin: (0.0, 0.0), transform: None, region, fade: 1.0 };
        run(painter, &mut walk, &list.commands, RenderTarget::Screen, frame);
    }
    painter.canvas_mut().reset_scissor();
    let timing = crate::layout::scene::timing_on();
    let t_flush = timing.then(Instant::now);
    flush(painter.canvas_mut());
    if let Some(t_flush) = t_flush {
        walk.split.flush += t_flush.elapsed();
    }
    // Recycle scratch targets only after flush; femtovg still executes queued calls at flush, as
    // `release_shadow_images` does for drop-shadow targets.
    let retired = painter.trim_layers(surface);
    painter.recycle_scratch(surface, walk.scratch.drain(..).chain(retired));
    (walk.drawn, walk.split)
}

/// Whether `commands` still use `layer`, at any depth.
fn holds(commands: &[DrawCmd], layer: &DrawCmd) -> bool {
    commands
        .iter()
        .any(|command| command.same_layer(layer) || command.draw.nested().is_some_and(|nested| holds(nested, layer)))
}

/// Flushes, then queues a fill so the next flush opens on a program switch (ADR-0256). Zero area,
/// so it writes no pixel, in or out of a partial update's damage.
/// ponytail: works around femtovg 0.27 opening each flush on program 0 without setting its view,
/// stale after any offscreen of another size; drop it for `canvas.flush()` once upstream sets the
/// view on reuse.
pub fn flush(canvas: &mut Canvas<OpenGl>) {
    canvas.flush();
    canvas.save();
    canvas.reset();
    let mut nothing = Path::new();
    nothing.rect(0.0, 0.0, 0.0, 0.0);
    canvas.fill_path(&nothing, &Paint::color(Color::rgbaf(0.0, 0.0, 0.0, 0.0)).with_anti_alias(false));
    canvas.restore();
}

/// Runs commands against `target`, recursively restoring parent images for nested clips. `scratch`
/// holds offscreen images until [`execute`] flushes.
fn run(painter: &mut TextPainter, walk: &mut Walk<'_, '_>, commands: &[DrawCmd], target: RenderTarget, frame: Frame) {
    let scale = walk.scale;
    let timing = crate::layout::scene::timing_on();
    let mut current_clip: Option<PhysicalRect> = None;
    let mut pushed = false;
    for command in commands {
        // `command.clip` already contains every ancestor intersection, so set the final scissor.
        let clip = command.clip;
        let scissor = clip.intersect(frame.region);
        // A transform's clip is untransformed; `repaint_region` took its drawn bounds whole or not at all.
        let bounds = if let Draw::Transformed { .. } = command.draw { super::command_bounds(command) } else { scissor };
        if bounds.intersect(frame.region).is_empty() {
            continue;
        }
        if current_clip != Some(scissor) {
            let canvas = painter.canvas_mut();
            let (x, y, w, h) = (
                scissor.x0 as f32,
                scissor.y0 as f32,
                (scissor.x1 - scissor.x0) as f32,
                (scissor.y1 - scissor.y0) as f32,
            );
            if frame.transform.is_some() {
                // Inside a group the scissor the group was entered under cuts what the matrix moved.
                if pushed {
                    canvas.restore();
                }
                canvas.save();
                pushed = true;
                canvas.intersect_scissor(x, y, w, h);
            } else {
                canvas.scissor(x, y, w, h);
            }
            current_clip = Some(scissor);
        }
        let rect = command.rect;
        let t0 = timing.then(Instant::now);
        match &command.draw {
            Draw::Path(path, scale) => vector_path::paint(painter.canvas_mut(), rect, path, *scale),
            Draw::Box { background, radius, border, widths, dash } => {
                if dash.lengths.is_empty() {
                    if !(frame.fade == 1.0 && draw_kept_box(painter, walk, command, target)) {
                        paint_box(painter.canvas_mut(), rect, radius, background, Some((border, *widths)));
                    }
                } else {
                    paint_box(painter.canvas_mut(), rect, radius, background, None);
                    let dash = vector_path::Dashes::new(dash, 1.0);
                    draw_dashed_border(painter, walk, rect, clip, radius, border, *widths, &dash, target);
                    current_clip = None;
                }
            }
            Draw::Text {
                content,
                runs,
                face,
                color,
                opacity,
                align,
                centered,
                caret,
                caret_on,
                caret_style,
                wrap,
                ..
            } => {
                let mut rect = rect;
                if *centered {
                    rect.y += ((rect.height - face.line_height * scale) / 2.0).max(0.0);
                }
                let draw = TextDraw {
                    text: content,
                    runs,
                    face,
                    color: *color,
                    opacity: *opacity,
                    align: *align,
                    caret: *caret,
                    caret_on: *caret_on,
                    caret_style: *caret_style,
                    wrap: *wrap,
                    laid_out: !*centered && wrap.is_none(),
                };
                draw_text(painter, walk, command, draw, rect, target);
            }
            Draw::Icon { names, px, alpha, color } => {
                if let Some(path) = image::icons::resolve(names, *px) {
                    let request = ImageRequest {
                        path: &path,
                        box_px: (*px, *px),
                        tint: *color,
                        fit: Fit::Contain,
                        blur_px: 0,
                        wants_size: false,
                        clock: None,
                        fit_inside: false,
                    };
                    let draw = FileDraw {
                        request,
                        rect,
                        alpha: *alpha,
                        load: Load::Inline,
                        radius: &node::Radii::default(),
                        scale,
                    };
                    draw_file(painter.canvas_mut(), walk.images, draw);
                }
            }
            Draw::Image {
                node,
                source,
                fit,
                box_px,
                alpha,
                load,
                retained,
                dissolve,
                shader,
                blur_px,
                radius,
                wants_size,
                playing,
            } => {
                let request = ImageRequest {
                    path: std::path::Path::new(source),
                    box_px: *box_px,
                    tint: None,
                    fit: *fit,
                    blur_px: *blur_px,
                    wants_size: *wants_size,
                    clock: Some((*node, *playing)),
                    fit_inside: false,
                };
                let draw = FileDraw { request, rect, alpha: *alpha, load: *load, radius, scale };
                let under = retained.as_deref().map(|under| draw.of(std::path::Path::new(under)));
                match dissolve {
                    Some(progress) => {
                        dissolve_image(painter, walk, (draw, under), (shader.as_ref(), *progress), (scissor, frame));
                    }
                    // The named source has no texture: still decoding, or a failure the cache has
                    // already logged once. Either way the node keeps its last picture rather than
                    // showing the surface behind it (ADR-0180). A cover that is itself gone --
                    // evicted despite the pin, or deleted from disk -- draws nothing.
                    None => {
                        if draw_file(painter.canvas_mut(), walk.images, draw).is_none()
                            && let Some(under) = under
                        {
                            draw_file(painter.canvas_mut(), walk.images, under);
                        }
                    }
                }
                // After the draw, which is what decodes or queues it (ADR-0183).
                if let Some(loaded) = walk.images.loaded(&request) {
                    walk.drawn.push(DrawnImage { node: *node, source: source.clone(), loaded });
                }
            }
            // `wayland::capture` staged this node's pixels, if any landed; `execute`'s
            // `captures.upload_landed` above already put them on the GPU this turn. Nothing yet
            // (unknown output, or no frame has arrived) draws nothing, matching `image`'s empty
            // `source`.
            Draw::Capture { node, target, fit, alpha, .. } => {
                let (crop, transform) = (walk.captures.crop(*node), walk.captures.transform(*node));
                if let Some((id, width, height)) = walk.captures.get_for_target(*node, target)
                    && let Some((fill, at, matrix)) =
                        image::capture::placement(rect, width, height, crop, *fit, transform)
                {
                    let canvas = painter.canvas_mut();
                    if let Some(matrix) = matrix {
                        canvas.save();
                        canvas.set_transform(&matrix);
                    }
                    let mut path = Path::new();
                    path.rect(fill.x, fill.y, fill.width, fill.height);
                    let paint = Paint::image(id, at.x, at.y, at.width, at.height, 0.0, *alpha);
                    canvas.fill_path(&path, &paint);
                    if matrix.is_some() {
                        canvas.restore();
                    }
                }
            }
            Draw::Shader { source, progress, params, images, alpha, .. } => {
                if let Some(shaders) = walk.shaders.as_mut() {
                    let images = sampler_images(painter.canvas_mut(), walk.images, images);
                    let run = shader_run(rect, scale, (scissor, frame), (*alpha, *progress), params, &images);
                    // SAFETY: as for `Draw::Image` above.
                    unsafe { shaders.stage.draw(shaders.gl, painter.canvas_mut(), Some(source), &run) };
                }
            }
            Draw::NodeMask { invert, radius, split, commands } => {
                draw_node_mask(painter, walk, rect, clip, *invert, radius, *split, commands, target, frame);
                current_clip = None;
            }
            Draw::Clipped { .. } => {
                draw_clipped(painter, walk, command, target, frame);
                current_clip = None;
            }
            Draw::Transformed { matrix, commands } => {
                let canvas = painter.canvas_mut();
                canvas.save();
                canvas.set_transform(&femtovg::Transform2D(*matrix));
                let transform = node::compose_affine(frame.transform.unwrap_or(node::IDENTITY_AFFINE), *matrix);
                let inner = Frame { transform: Some(transform), region: super::UNCLIPPED, ..frame };
                run(painter, walk, commands, target, inner);
                painter.canvas_mut().restore();
                current_clip = None;
            }
            Draw::Shadow { shadow, radius, knockout } => {
                paint_shadow(painter.canvas_mut(), rect, *shadow, radius, *knockout)
            }
            Draw::InsetShadow { shadow, radius, widths } => match &radius.2 {
                Some(shape) => paint_shape_inset(painter, walk, command, shape, target),
                None => paint_inset_shadow(painter.canvas_mut(), rect, *shadow, radius, *widths),
            },
            Draw::Layer { .. } => {
                draw_layer(painter, walk, command, target, frame);
                current_clip = None;
            }
            Draw::Backdrop { .. } => draw_backdrop(painter, walk, command, target),
        }
        let split = &mut walk.split;
        let spent = match command.draw {
            Draw::Path(..) => &mut split.paths,
            Draw::Box { .. } => &mut split.boxes,
            Draw::Text { .. } => &mut split.text,
            Draw::Icon { .. } => &mut split.icons,
            _ => continue,
        };
        if let Some(t0) = t0 {
            *spent += t0.elapsed();
        }
    }
    if pushed {
        painter.canvas_mut().restore();
    }
}

/// A cross's config shader, its `params` and `images`.
type CrossShader = (std::path::PathBuf, Vec<node::ShaderParam>, Vec<super::SamplerFile>);

/// A [`Draw::Image`] mid cross-dissolve: `draw` fades in over `under`. `at` is the scissor and
/// frame it runs under.
fn dissolve_image(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    (draw, under): (FileDraw<'_>, Option<FileDraw<'_>>),
    (shader, progress): (Option<&CrossShader>, f32),
    (scissor, frame): (PhysicalRect, Frame),
) {
    let FileDraw { rect, alpha, radius, .. } = draw;
    let scale = walk.scale;
    let tiled = draw.request.fit == Fit::Tile;
    // Asked for whether or not a pixel of it is visible yet: the answer is about the texture, and
    // it is what starts the run (ADR-0183).
    let to = file_texture(painter.canvas_mut(), walk.images, draw);
    let from = under.and_then(|under| file_texture(painter.canvas_mut(), walk.images, under));

    // The stage takes the whole cross, both endpoints at once, which is the only way an effect can
    // be anything but a fade (ADR-0184) -- and, with no effect named, the only way a fade composes
    // exactly (ADR-0186). It needs both textures and a context; without either, the two draws
    // below take the frame, which is why they were built first and why they stay.
    let crossed = match (walk.shaders.as_mut(), from, to) {
        (Some(shaders), Some((from, from_rect)), Some((to, to_rect))) => {
            let (params, files) =
                shader.map_or((&[][..], &[][..]), |(_, params, files)| (params.as_slice(), files.as_slice()));
            let images = sampler_images(painter.canvas_mut(), walk.images, files);
            // The incoming picture's visible box, so the cross ends where the plain draw resumes.
            let seen = if tiled { rect } else { to_rect.intersect(rect) };
            let round = LogicalRect {
                x: (seen.x - rect.x) / scale,
                y: (seen.y - rect.y) / scale,
                width: seen.width / scale,
                height: seen.height / scale,
            };
            let run = image_shader::Run {
                cross: Some(image_shader::Cross { from, to, from_rect, to_rect, tiled }),
                radii: (radius.clone() * (1.0 / scale)).fit(round.width, round.height),
                round,
                ..shader_run(rect, scale, (scissor, frame), (alpha, progress), params, &images)
            };
            let effect = shader.map(|(path, ..)| path.as_path());
            // SAFETY: `Shaders` is built only with `gl` current on this thread and shared with the
            // canvas, which is what `draw` requires.
            unsafe { shaders.stage.draw(shaders.gl, painter.canvas_mut(), effect, &run) }
        }
        _ => false,
    };
    // Last resort, and an approximation: the outgoing at its own full alpha with the incoming
    // fading in over it. Exact for opaque endpoints at full opacity, and wrong otherwise -- at
    // `alpha` 0.5 and `progress` 0.5 these two draws compose to 0.625 where 0.5 is right, showing
    // the surface's ground through the middle (ADR-0181, corrected by ADR-0186).
    //
    // Reached when there is no GL context, when either endpoint has no texture yet, or when even
    // the engine's own shader would not build. The first is the test harness; the rest are real
    // and are why this stays.
    if !crossed {
        if let Some((id, fitted)) = from {
            fill_image_rounded(painter.canvas_mut(), id, fitted, rect, radius, alpha, tiled);
        }
        if let Some((id, fitted)) = to {
            fill_image_rounded(painter.canvas_mut(), id, fitted, rect, radius, alpha * progress, tiled);
        }
    }
}

/// The [`image_shader::Run`] fields a `shader` node and a cross-dissolve share; a node's rounds its whole box.
fn shader_run<'a>(
    rect: LogicalRect,
    scale: f32,
    (clip, frame): (PhysicalRect, Frame),
    (opacity, progress): (f32, f32),
    params: &'a [node::ShaderParam],
    images: &'a [(&'a str, Option<femtovg::ImageId>)],
) -> image_shader::Run<'a> {
    image_shader::Run {
        cross: None,
        rect,
        logical_size: (rect.width / scale, rect.height / scale),
        transform: frame.transform,
        clip,
        target_size: frame.size,
        target_origin: frame.origin,
        opacity,
        radii: node::Radii::default(),
        round: rect,
        progress,
        params,
        images,
    }
}

/// Draws `draw` at `rect`. Under a transform femtovg cannot bake into its glyph atlas (rotate, skew, flip,
/// non-uniform scale, its test and 1e-3 tolerance) it fills each outline ~0.5 px fat per edge, so the
/// run goes upright into a scratch at the transform's scale and is composited under it.
fn draw_text(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    command: &DrawCmd,
    draw: TextDraw<'_>,
    rect: LogicalRect,
    target: RenderTarget,
) {
    if draw.opacity <= 0.0 {
        return;
    }
    let m = painter.canvas_mut().transform().0;
    let baked =
        m[1].abs() < 1e-3 && m[2].abs() < 1e-3 && (m[0] - m[3]).abs() < 1e-3 * m[0].abs().max(1.0) && m[0] > 0.0;
    // Sixteenths, so a rotation tween at one scale reuses the raster.
    let scale = ((m[0] * m[3] - m[1] * m[2]).abs().sqrt() * 16.0).round() / 16.0;
    // ponytail: the raster is kept per command in the layer cache, so one command under two scales
    // in a frame redraws each; a blinking caret is not kept. Margin of one em.
    // Ink past the box (a descender under a tight line, an italic's overhang) is kept by the margin.
    let margin = draw.face.font_size * walk.scale;
    let area = super::grow(rect, margin);
    let size = ((area.width * scale).ceil() as usize, (area.height * scale).ceil() as usize);
    if baked || !scale.is_finite() || size.0 == 0 || size.1 == 0 {
        draw_glyphs(painter, walk, draw, rect, target);
        return;
    }
    let steady = draw.caret.is_none();
    let kept = painter.layer(walk.surface, command).filter(|(.., used)| *used == size);
    let image = match kept {
        Some(((_, image), ..)) => image,
        None => {
            // Pooled, not snug: `raster` clears the slack, and the one-em margin leaves the raster's
            // edge transparent too, so sampling past it reads what `CLAMP_TO_EDGE` would (ADR-0425).
            let Some(image) = scratch(painter, walk, size, false) else {
                draw_glyphs(painter, walk, draw, rect, target);
                return;
            };
            raster(painter, walk, draw, rect, (image, area, scale, size));
            // A blinking caret changes the pixels under an unchanged command.
            if steady {
                walk.scratch.retain(|(id, _)| *id != image);
                let old = painter.keep_layer(walk.surface, command, (Vec::new(), image), true, size);
                walk.scratch.extend(old);
            }
            image
        }
    };
    let canvas = painter.canvas_mut();
    canvas.set_render_target(target);
    let paint = pooled_paint(canvas, image, size, area, 1.0);
    canvas.fill_path(&box_path(area, &node::Radii::default()), &paint);
}

/// [`TextPainter::draw_text`] onto `target`. femtovg draws a colour glyph at full alpha whatever its
/// paint says, so a faded run of them goes into a scratch composited at the text's opacity (#216).
/// ponytail: one scratch per run of colour glyphs, redrawn each paint, and under a scale that puts the
/// glyphs on exact half pixels femtovg's nearest sampling can round them 1 px apart from a direct draw;
/// upgrade: femtovg keeping the paint's alpha.
fn draw_glyphs(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    draw: TextDraw<'_>,
    rect: LogicalRect,
    target: RenderTarget,
) {
    let (scale, opacity) = (walk.scale, draw.opacity);
    painter.draw_text(draw, rect, scale, &mut |painter, ink, fill| {
        let canvas = painter.canvas_mut();
        let transform = canvas.transform();
        // Whole target pixels, so the glyphs rasterize and composite as they would drawn directly.
        let at = crate::geometry::snap_to_physical(node::transformed_bounds(transform.0, ink), 1.0);
        let at = at.intersect(PhysicalRect { x0: 0, y0: 0, x1: canvas.width() as i32, y1: canvas.height() as i32 });
        if at.is_empty() {
            return;
        }
        let used = effects::rect_size(at);
        let Some(image) = scratch(painter, walk, used, false) else { return fill(painter) };
        let canvas = painter.canvas_mut();
        draw_into(canvas, image, Some(used));
        canvas.scissor(0.0, 0.0, used.0 as f32, used.1 as f32);
        canvas.translate(-at.x0 as f32, -at.y0 as f32);
        canvas.set_transform(&transform);
        fill(painter);
        let canvas = painter.canvas_mut();
        canvas.restore();
        canvas.set_render_target(target);
        canvas.save();
        canvas.reset_transform();
        let at = LogicalRect { x: at.x0 as f32, y: at.y0 as f32, width: used.0 as f32, height: used.1 as f32 };
        let paint = pooled_paint(canvas, image, used, at, opacity).with_anti_alias(false);
        canvas.fill_path(&box_path(at, &node::Radii::default()), &paint);
        canvas.restore();
    });
}

/// Draws a box whose gradient femtovg rebuilds on every flush once into a pooled raster of its
/// clip, kept per command, and composites that: the rebuild was about 11% of a core on
/// `tools/heavy-shell`'s effects window (ADR-0427). Only a command the surface's last paint drew
/// too, so a gradient that changes every frame stays direct; only where the raster lands texel on
/// pixel; and up to a quarter of the layer budget, so one wallpaper-sized box cannot evict blurs
/// and shadows. False leaves the box to draw directly.
/// ponytail: a box rastered while its layer's effect animated stays kept, unread, once that layer
/// is kept, held for the effect's next animation; it counts against the layer budget until the box
/// changes or leaves. Refreshing a box's hold only when drawn is the upgrade, at the price of
/// evicting every gradient box outside a partial repaint.
fn draw_kept_box(painter: &mut TextPainter, walk: &mut Walk<'_, '_>, command: &DrawCmd, target: RenderTarget) -> bool {
    let Draw::Box { background, radius, border, widths, .. } = &command.draw else { return false };
    let border_gradient = match border {
        node::BorderPaint::Gradient(gradient) if *widths != node::EdgeInsets::default() => Some(gradient),
        _ => None,
    };
    let mut gradients = background
        .iter()
        .filter_map(|fill| match fill {
            node::Fill::Gradient(gradient) => Some(gradient),
            node::Fill::Color(_) => None,
        })
        .chain(border_gradient);
    let clip = command.clip;
    let used = effects::rect_size(clip);
    if !gradients.any(rebuilt_each_flush)
        || !offscreen::aligned(painter.canvas_mut())
        || used.0 == 0
        || used.1 == 0
        || used.0.next_multiple_of(64) * used.1.next_multiple_of(64) * 4 > crate::text::atlas::LAYER_BYTES / 4
    {
        return false;
    }
    let image = match painter.layer(walk.surface, command) {
        Some(((_, image), ..)) => image,
        None => {
            if !painter.repeated_box(walk.surface, command) {
                return false;
            }
            let Some(image) = scratch(painter, walk, used, false) else { return false };
            let canvas = painter.canvas_mut();
            draw_into(canvas, image, Some(canvas.image_size(image).unwrap_or(used)));
            canvas.scissor(0.0, 0.0, used.0 as f32, used.1 as f32);
            canvas.translate(-(clip.x0 as f32), -(clip.y0 as f32));
            paint_box(canvas, command.rect, radius, background, Some((border, *widths)));
            canvas.restore();
            walk.scratch.retain(|(id, _)| *id != image);
            let retired = painter.keep_layer(walk.surface, command, (Vec::new(), image), false, used);
            walk.scratch.extend(retired);
            image
        }
    };
    let canvas = painter.canvas_mut();
    canvas.set_render_target(target);
    let at = LogicalRect { x: clip.x0 as f32, y: clip.y0 as f32, width: used.0 as f32, height: used.1 as f32 };
    // Whole pixels: a fringe would only blend the edge row again.
    let paint = pooled_paint(canvas, image, used, at, 1.0).with_anti_alias(false);
    canvas.fill_path(&box_path(at, &node::Radii::default()), &paint);
    true
}

/// `draw` upright into the `size` top-left of `image`, which covers `area` at `scale`; the rest is
/// cleared and stays clear.
fn raster(
    painter: &mut TextPainter,
    walk: &mut Walk<'_, '_>,
    draw: TextDraw<'_>,
    rect: LogicalRect,
    (image, area, scale, size): (ImageId, LogicalRect, f32, (usize, usize)),
) {
    let canvas = painter.canvas_mut();
    draw_into(canvas, image, Some(canvas.image_size(image).unwrap_or(size)));
    // Ink past the margin (overflowing lines, a tall selection) stops at the used part, as the
    // texture's own edge stopped it when rasters were exact-size, and the slack stays clear.
    canvas.scissor(0.0, 0.0, size.0 as f32, size.1 as f32);
    canvas.set_transform(&femtovg::Transform2D([scale, 0.0, 0.0, scale, -area.x * scale, -area.y * scale]));
    draw_glyphs(painter, walk, draw, rect, RenderTarget::Image(image));
    painter.canvas_mut().restore();
}

/// A shader's `images` entries and their textures, decoded on a worker: inline, an 8K file stalled
/// every surface for 300 ms (#208). See [`ImageCache::sampler`] for one still decoding.
fn sampler_images<'a>(
    canvas: &mut Canvas<OpenGl>,
    cache: &mut ImageCache,
    files: &'a [super::SamplerFile],
) -> Vec<(&'a str, Option<ImageId>)> {
    let mut load = |name, path: &str, owner| cache.sampler(canvas, owner, name, std::path::Path::new(path));
    files.iter().map(|(name, path, _, owner)| (name.as_str(), load(name, path, *owner))).collect()
}

/// File-draw parameters shared by icon and image commands. The request's `tint` is `None` for an
/// `image`, which names a file the config chose rather than a themed icon, and its `blur_px` is
/// `0` for an icon, which has no `source_blur` (ADR-0240).
#[derive(Debug, Clone, Copy)]
struct FileDraw<'a> {
    request: ImageRequest<'a>,
    rect: LogicalRect,
    alpha: f32,
    load: Load,
    radius: &'a node::Radii,
    /// Buffer px per logical px: a tile is the texture's size in logical px.
    scale: f32,
}

impl<'a> FileDraw<'a> {
    /// The same draw of another file, a `retain` cover's.
    fn of(self, path: &'a std::path::Path) -> Self {
        Self { request: ImageRequest { path, ..self.request }, ..self }
    }
}

/// Cache lookup and one `fill_path` over the fitted rect. Filling the full box with a `Contain`
/// paint would let femtovg clamp the outer pixel row into the letterbox; `Cover` is cropped by the
/// run's scissor.
/// `None` when it drew nothing, which is how an `image` learns its source has no texture yet and
/// its `retain` cover should take the frame (ADR-0180).
fn draw_file(canvas: &mut Canvas<OpenGl>, images: &mut ImageCache, draw: FileDraw) -> Option<()> {
    let (id, fitted) = file_texture(canvas, images, draw)?;
    let tiled = draw.request.fit == Fit::Tile;
    fill_image_rounded(canvas, id, fitted, draw.rect, draw.radius, draw.alpha, tiled);
    Some(())
}

/// The texture for `file` and the rect its `fit` puts it in, without drawing it. Split out because
/// a shader cross needs both endpoints' textures and rects and draws neither itself (ADR-0184).
fn file_texture(
    canvas: &mut Canvas<OpenGl>,
    images: &mut ImageCache,
    draw: FileDraw,
) -> Option<(ImageId, LogicalRect)> {
    let FileDraw { request, rect, load, scale, .. } = draw;
    let exact = images.image(canvas, &request, load);
    let id = exact.or_else(|| (load == Load::Background).then(|| images.stand_in(canvas, &request)).flatten())?;
    let (width, height) = canvas.image_size(id).ok()?;
    Some((id, image::fitted_rect(rect, width as f32 * scale, height as f32 * scale, request.fit)))
}

fn fill_image(canvas: &mut Canvas<OpenGl>, id: ImageId, fitted: LogicalRect) {
    fill_image_rounded(canvas, id, fitted, fitted, &node::Radii::default(), 1.0, false);
}

/// `radius` rounds what shows: `fitted` clipped to the box, so `Contain` rounds the picture and
/// `Cover` the box. The pattern keeps `fitted`'s placement; `tiled` repeats it over the whole box.
fn fill_image_rounded(
    canvas: &mut Canvas<OpenGl>,
    id: ImageId,
    fitted: LogicalRect,
    rect: LogicalRect,
    radius: &node::Radii,
    alpha: f32,
    tiled: bool,
) {
    let shown = match (tiled, radius.is_zero()) {
        (true, _) => rect,
        (false, true) => fitted,
        (false, false) => fitted.intersect(rect),
    };
    let path = box_path(shown, radius);
    canvas.fill_path(&path, &Paint::image(id, fitted.x, fitted.y, fitted.width, fitted.height, 0.0, alpha));
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::tests::resolved_surface;
    use super::*;

    use std::ffi::c_void;

    use khronos_egl as egl;
    use mlua::Lua;

    use crate::layout::node::MoveTween;
    use crate::layout::scene::LogicalSize;
    use crate::text::shaping::{ShapeRequest, ShapingHandle};

    const PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

    /// Every GL-test skip goes here: a GPU box sets `MANTLE_REQUIRE_GL` so a skip fails the test.
    fn skip(why: std::fmt::Arguments) {
        assert!(std::env::var_os("MANTLE_REQUIRE_GL").is_none_or(|v| v.is_empty()), "{why}");
        eprintln!("{why}");
    }

    /// `None` on any failure, with an `eprintln!` naming which step -- "EGL init failed, skip" is
    /// the gate a driverless CI box takes; this machine has a working Mesa/Iris (and llvmpipe
    /// under `LIBGL_ALWAYS_SOFTWARE=1`) and is expected to actually run every test below.
    ///
    /// Returns just the `Instance`: `Display`/`Surface`/`Context` are bare handle newtypes with no
    /// `Drop` impl, so they need no further Rust-side ownership once `make_current` below has
    /// bound them to this thread; only `instance` is read again, for `get_proc_address` in
    /// [`text_painter`]. Binds a pbuffer surface current before returning.
    pub(crate) fn init_headless_egl(width: i32, height: i32) -> Option<egl::Instance<egl::Static>> {
        init_headless_egl_two_surfaces(width, height).map(|(instance, ..)| instance)
    }

    /// A `glow` context over `instance`'s current one.
    pub(crate) fn test_gl(instance: &egl::Instance<egl::Static>) -> glow::Context {
        // SAFETY: the caller's `init_headless_egl` made this context current on this thread.
        unsafe {
            glow::Context::from_loader_function(|s| {
                instance.get_proc_address(s).map_or(std::ptr::null(), |f| f as *const c_void)
            })
        }
    }

    /// Builds a `TextPainter` against `instance`'s already-current context, from the same
    /// `font_chain_data` `paint_surface` registers (ADR-0211).
    pub(crate) fn text_painter(
        instance: &egl::Instance<egl::Static>,
        shaping: &ShapingHandle,
        width: u32,
        height: u32,
    ) -> Option<TextPainter> {
        TextPainter::new(
            |s| instance.get_proc_address(s).map_or(std::ptr::null(), |f| f as *const c_void),
            std::rc::Rc::new(test_gl(instance)),
            width,
            height,
            shaping.clone(),
        )
        .map_err(|e| skip(format_args!("EGL init failed, skip: FemtoVG init: {e}")))
        .ok()
    }

    /// A `width`x`height` headless context and a painter on it; `None` skips the test without one.
    pub(crate) fn test_painter(width: u32, height: u32) -> Option<(egl::Instance<egl::Static>, TextPainter)> {
        let instance = init_headless_egl(width as i32, height as i32)?;
        let painter = text_painter(&instance, &ShapingHandle::spawn(), width, height)?;
        Some((instance, painter))
    }

    /// `#RRGGBBAA` at logical `(x, y)` from `canvas.screenshot()` -- femtovg's own `screenshot`
    /// already does the GL readback and the row flip, so this harness needs no raw `glReadPixels`.
    /// `scale` here is always `1.0`, so logical and physical pixel coordinates coincide.
    pub(super) fn pixel_at(canvas: &mut Canvas<OpenGl>, x: usize, y: usize) -> (u8, u8, u8, u8) {
        pixels_at(canvas, &[(x, y)])[0]
    }

    /// [`pixel_at`] for each of `points`, from one readback: each screenshot copies the whole target.
    pub(super) fn pixels_at(canvas: &mut Canvas<OpenGl>, points: &[(usize, usize)]) -> Vec<(u8, u8, u8, u8)> {
        let image = canvas.screenshot().expect("screenshot reads back the pbuffer's own framebuffer");
        points.iter().map(|&(x, y)| image[(x, y)]).map(|px| (px.r, px.g, px.b, px.a)).collect()
    }

    /// The EGL harness returning the pieces [`init_headless_egl`] hides, so one context can be made
    /// current against two different draw surfaces.
    fn init_headless_egl_two_surfaces(
        width: i32,
        height: i32,
    ) -> Option<(egl::Instance<egl::Static>, egl::Display, egl::Context, egl::Surface, egl::Surface)> {
        let instance = egl::Instance::new(egl::Static);

        // SAFETY: `eglGetPlatformDisplay` with `EGL_PLATFORM_SURFACELESS_MESA` takes no native
        // handle -- `EGL_DEFAULT_DISPLAY` is the null sentinel the extension defines -- and the
        // attribute list is a `EGL_NONE`-terminated slice, which is the contract for this call.
        let display = match unsafe {
            instance.get_platform_display(PLATFORM_SURFACELESS_MESA, egl::DEFAULT_DISPLAY, &[egl::ATTRIB_NONE])
        } {
            Ok(d) => d,
            Err(e) => {
                skip(format_args!("EGL init failed, skip: eglGetPlatformDisplay(SURFACELESS_MESA): {e}"));
                return None;
            }
        };
        if let Err(e) = instance.initialize(display) {
            skip(format_args!("EGL init failed, skip: eglInitialize: {e}"));
            return None;
        }
        if let Err(e) = instance.bind_api(egl::OPENGL_ES_API) {
            skip(format_args!("EGL init failed, skip: eglBindAPI(OPENGL_ES_API): {e}"));
            return None;
        }
        let attribs = [
            egl::SURFACE_TYPE,
            egl::PBUFFER_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            egl::ALPHA_SIZE,
            8,
            egl::STENCIL_SIZE,
            8,
            egl::NONE,
        ];
        let config = match instance.choose_first_config(display, &attribs) {
            Ok(Some(c)) => c,
            Ok(None) => {
                skip(format_args!("EGL init failed, skip: no EGL config satisfies PBUFFER+GLES3+8-bit-RGBA"));
                return None;
            }
            Err(e) => {
                skip(format_args!("EGL init failed, skip: eglChooseConfig: {e}"));
                return None;
            }
        };
        let pbuffer_attribs = [egl::WIDTH, width, egl::HEIGHT, height, egl::NONE];
        let mut surfaces = Vec::new();
        for _ in 0..2 {
            match instance.create_pbuffer_surface(display, config, &pbuffer_attribs) {
                Ok(s) => surfaces.push(s),
                Err(e) => {
                    skip(format_args!("EGL init failed, skip: eglCreatePbufferSurface: {e}"));
                    return None;
                }
            }
        }
        let context_attribs = [egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE];
        let context = match instance.create_context(display, config, None, &context_attribs) {
            Ok(c) => c,
            Err(e) => {
                skip(format_args!("EGL init failed, skip: eglCreateContext: {e}"));
                return None;
            }
        };
        if let Err(e) = instance.make_current(display, Some(surfaces[0]), Some(surfaces[0]), Some(context)) {
            skip(format_args!("EGL init failed, skip: eglMakeCurrent: {e}"));
            return None;
        }
        Some((instance, display, context, surfaces[0], surfaces[1]))
    }

    #[test]
    fn one_canvas_draws_correctly_across_two_surfaces_sharing_one_context() {
        let Some((instance, display, context, first, second)) = init_headless_egl_two_surfaces(64, 64) else { return };
        let lua = Lua::new();
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 64, 64) else { return };

        let red = resolved_surface(
            &lua,
            r##"return panel { id = "bar", width = 64, height = 64, child = rect { width = "fill", height = "fill", background = "#FF0000FF" } }"##,
            LogicalSize { width: 64.0, height: 64.0 },
        );
        painter.resize(64, 64);
        paint_tree(&mut painter, &mut ImageCache::new(), &red, 1.0);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (255, 0, 0, 255));

        instance.make_current(display, Some(second), Some(second), Some(context)).expect("switching the draw surface");
        let green = resolved_surface(
            &lua,
            r##"return panel { id = "bar", width = 32, height = 32, child = rect { width = "fill", height = "fill", background = "#00FF00FF" } }"##,
            LogicalSize { width: 32.0, height: 32.0 },
        );
        painter.resize(32, 32);
        paint_tree(&mut painter, &mut ImageCache::new(), &green, 1.0);
        assert_eq!(
            pixel_at(painter.canvas_mut(), 16, 16),
            (0, 255, 0, 255),
            "the shared canvas must still draw correctly after eglMakeCurrent moved it to another surface"
        );

        instance.make_current(display, Some(first), Some(first), Some(context)).expect("switching back");
        painter.resize(64, 64);
        assert_eq!(
            pixel_at(painter.canvas_mut(), 32, 32),
            (255, 0, 0, 255),
            "the first surface's own framebuffer must be untouched by what was drawn into the second"
        );
    }

    #[test]
    fn a_capture_target_change_never_paints_the_old_targets_pixels() {
        use crate::image::capture::{DamageRect, PendingFrame};
        let instance = init_headless_egl(64, 64).expect("capture regression requires headless EGL");
        let lua = Lua::new();
        let shaping = ShapingHandle::spawn();
        let mut painter = text_painter(&instance, &shaping, 64, 64).unwrap();
        let root = |target: &str| {
            resolved_surface(
                &lua,
                &format!(
                    "return panel {{ id = 'bar', width = 64, height = 64, child = capture {{ {target}, width = 64, height = 64 }} }}"
                ),
                LogicalSize { width: 64.0, height: 64.0 },
            )
        };
        let before = build(&root("output = 'DP-1'"), 1.0, None);
        let after = build(&root("window = '0xa11ce'"), 1.0, None);
        let mut sources = Vec::new();
        before.capture_nodes(&mut sources);
        let old = sources.pop().unwrap();
        after.capture_nodes(&mut sources);
        assert_eq!(old.node, sources[0].node);
        let mut captures = CaptureCache::default();
        captures.set_target(old.node, old.target.clone());
        captures.stage(
            old.node,
            PendingFrame {
                has_alpha: false,
                width: 64,
                height: 64,
                y_offset: 0,
                pixels: [0, 0, 255, 255].repeat(64 * 64),
                damage: vec![DamageRect::full(64, 64)],
            },
        );
        let mut images = ImageCache::inline();
        let region = [PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 64 }];
        execute("preview", &mut painter, &mut images, &mut captures, &before, 1.0, (64.0, 64.0), &region, None);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (255, 0, 0, 255));
        // A buffer red on its left, blue on its right, turned 90: its left is the upright top.
        let row = [[0, 0, 255, 255].repeat(32), [255, 0, 0, 255].repeat(32)].concat();
        let full = vec![DamageRect::full(64, 64)];
        let pixels = row.repeat(64);
        let frame = PendingFrame { has_alpha: false, width: 64, height: 64, y_offset: 0, pixels, damage: full };
        captures.stage(old.node, frame);
        captures.set_transform(old.node, wayland_client::protocol::wl_output::Transform::_90);
        execute("preview", &mut painter, &mut images, &mut captures, &before, 1.0, (64.0, 64.0), &region, None);
        assert_eq!(pixel_at(painter.canvas_mut(), 48, 16), (255, 0, 0, 255), "top right");
        assert_eq!(pixel_at(painter.canvas_mut(), 16, 48), (0, 0, 255, 255), "bottom left");
        execute("preview", &mut painter, &mut images, &mut captures, &after, 1.0, (64.0, 64.0), &region, None);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (0, 0, 0, 0));
        assert!(captures.get(old.node).is_some(), "the old texture still exists before protocol reconciliation");
        captures.forget(old.node);
        assert!(captures.poll().contains(&old.node), "closing a target clears even a static preview");
    }

    #[test]
    fn a_scaled_buffer_paints_boxes_and_paths_at_physical_edges() {
        for (scale, extent) in [(1.5, 96), (2.0, 128)] {
            let lua = Lua::new();
            let Some((_, mut painter)) = test_painter(extent as u32, extent as u32) else { return };
            let root = resolved_surface(
                &lua,
                r##"return panel { id = "bar", width = 64, height = 64, child = rect { width = "fill", height = "fill", children = {
                    rect { width = 16, height = 16, background = "#FF0000FF" },
                    path { width = 16, height = 16, margin = { left = 24 }, fill = "#00FF00FF",
                        commands = { { op = "M", points = { 0, 0 } }, { op = "L", points = { 16, 0 } },
                            { op = "L", points = { 16, 16 } }, { op = "L", points = { 0, 16 } },
                            { op = "Z", points = {} } } },
                    path { width = 16, height = 16, margin = { left = 44 }, fill = "#0000FFFF",
                        commands = { { op = "A", points = { 8, 8, 8, 0, 180 } } } },
                    path { width = 32, height = 16, margin = { top = 32 }, stroke = "#FFFFFFFF", stroke_width = 4, taper_start = 8,
                        shift = { x = 8, y = 4 }, commands = { { op = "M", points = { 0, 4 } }, { op = "L", points = { 16, 4 } } } },
                    path { width = 16, height = 16, margin = { top = 48 }, stroke = "#FFFFFFFF", stroke_width = 4, taper_end = 8,
                        commands = { { op = "M", points = { 0, 8 } }, { op = "L", points = { 16, 8 } } } },
                    path { width = 16, height = 16, margin = { left = 40, top = 40 }, fill = "#FFFFFFFF",
                        commands = { { op = "M", points = { 0, 0 } }, { op = "L", points = { 16, 0 } },
                            { op = "corner", points = { 16, 16 }, radius = 8 }, { op = "L", points = { 0, 16 } },
                            { op = "Z", points = {} } } }
                } } }"##,
                LogicalSize { width: 64.0, height: 64.0 },
            );
            paint_tree(&mut painter, &mut ImageCache::new(), &root, scale);
            assert_eq!(
                pixel_at(painter.canvas_mut(), (8.0 * scale) as usize, (8.0 * scale) as usize),
                (255, 0, 0, 255)
            );
            assert_eq!(
                pixel_at(painter.canvas_mut(), (32.0 * scale) as usize, (8.0 * scale) as usize),
                (0, 255, 0, 255)
            );
            assert_eq!(pixel_at(painter.canvas_mut(), (18.0 * scale) as usize, (8.0 * scale) as usize).3, 0);
            // A half disc: scaling its sweep would fill the upper half too.
            let mut at = |x: f32, y: f32| pixel_at(painter.canvas_mut(), (x * scale) as usize, (y * scale) as usize);
            assert_eq!(at(52.0, 12.0), (0, 0, 255, 255));
            assert_eq!(at(48.0, 4.0).3, 0);
            // Its right edge and its rim at 45°: centre, radius and curve handles all scale.
            assert!(at(59.0, 9.0).2 > 240 && at(57.0, 13.0).2 > 240, "{:?} {:?}", at(59.0, 9.0), at(57.0, 13.0));
            // A corner rounded 8 px leaves the square's own corner bare.
            assert_eq!(at(50.0, 50.0).3, 255);
            assert_eq!(at(55.0, 55.0).3, 0);
            // A 4 px stroke shifted to x 8..24 at y 40: at its edge only with both scaled.
            assert!(at(22.0, 41.5).3 > 240, "{:?}", at(22.0, 41.5));
            // Its 8 px taper scales too: 4 px in, it is half as wide; so does a taper at the far end.
            assert_eq!(at(12.0, 41.5).3, 0);
            assert_eq!((at(4.0, 57.5).3, at(12.0, 57.5).3), (255, 0));
            assert_eq!(at(4.0, 40.0).3, 0);
        }
    }

    #[test]
    fn text_ink_grows_with_the_buffer_without_changing_layout() {
        let mut bounds = Vec::new();
        for (scale, extent) in [(1.0, 64), (2.0, 128)] {
            let lua = Lua::new();
            let Some((_, mut painter)) = test_painter(extent as u32, extent as u32) else { return };
            let root = resolved_surface(
                &lua,
                r##"return panel { id = "bar", width = 64, height = 64,
                    child = text { content = "Hi", width = 64, height = 32, font_size = 20,
                        foreground = "#FFFFFFFF" } }"##,
                LogicalSize { width: 64.0, height: 64.0 },
            );
            paint_tree(&mut painter, &mut ImageCache::new(), &root, scale);
            let screenshot = painter.canvas_mut().screenshot().expect("text pixels");
            let mut ink = Vec::new();
            for y in 0..extent as usize {
                for x in 0..extent as usize {
                    if screenshot[(x, y)].a > 128 {
                        ink.push((x, y));
                    }
                }
            }
            assert!(!ink.is_empty());
            bounds.push((ink.iter().map(|(x, _)| *x).max().unwrap(), ink.iter().map(|(_, y)| *y).max().unwrap()));
        }
        assert!((bounds[1].0 as i32 - (bounds[0].0 * 2) as i32).abs() <= 3, "{bounds:?}");
        assert!((bounds[1].1 as i32 - (bounds[0].1 * 2) as i32).abs() <= 3, "{bounds:?}");
    }

    /// Paints `child` inside a 64x64 panel with no fill and reads back the pixels at `points`.
    pub(super) fn paint_points(child: &str, points: &[(usize, usize)]) -> Option<Vec<(u8, u8, u8, u8)>> {
        let src = format!(r#"return panel {{ id = "bar", width = 64, height = 64, child = {child} }}"#);
        paint_with_gl(&src, (64, 64), points)
    }

    /// A ripple scaled about its centre past its button stays inside the button's box.
    #[test]
    fn a_scaled_child_paints_nothing_outside_its_parents_box() {
        for origin in ["", ", origin = { x = 0, y = 0 }"] {
            let src = format!(
                r##"return panel {{ id = "bar", width = 300, height = 100, child = rect {{ width = 224, height = 48, clip = "box",
                    children = {{ rect {{ width = 224, height = 48, background = "#ff0000", scale = 6{origin} }} }} }} }}"##
            );
            let Some(px) =
                paint_with_gl(&src, (300, 100), &[(112, 24), (225, 24), (228, 24), (112, 49), (112, 52), (250, 24)])
            else {
                return;
            };
            assert_eq!(px[0].3, 255, "{origin}: {px:?}");
            assert!(px[1..].iter().all(|p| p.3 == 0), "{origin}: {px:?}");
        }
    }

    #[test]
    fn svg_text_draws_through_images_icons_and_masks_with_paths_and_window_capture() {
        use crate::image::capture::{DamageRect, PendingFrame};
        let instance = init_headless_egl(64, 64).expect("SVG integration test requires headless EGL");
        let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/shots/fonts/fonts.conf");
        let shaping = ShapingHandle::spawn_with(Some(config));
        shaping.set_chain(&["Noto Sans".into()], &[]);
        let mut painter = text_painter(&instance, &shaping, 64, 64).expect("FemtoVG context");
        let mut images = ImageCache::inline().with_fonts(shaping.clone());
        let dir = tempfile::tempdir().unwrap();
        let svg = dir.path().join("letter.svg");
        std::fs::write(&svg, r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><text x="4" y="50" font-size="48" fill="currentColor">M</text></svg>"#).unwrap();
        let lua = Lua::new();
        let mut coverage = Vec::new();
        for child in [
            format!(r#"image {{ source = "{}", width = 64, height = 64 }}"#, svg.display()),
            format!(r##"icon {{ name = "{}", size = 64, foreground = "#FF0000" }}"##, svg.display()),
            format!(
                r##"rect {{ width = 64, height = 64, background = "#00FF00", mask = {{ source = "{}" }} }}"##,
                svg.display()
            ),
            format!(
                r##"rect {{ width = 64, height = 64, mask = {{ node = "shape" }}, children = {{
                    rect {{ id = "shape", width = 64, height = 64, mask = {{ source = "{}" }}, children = {{
                        path {{ width = 64, height = 64, fill = "#FFFFFF", commands = {{
                            {{ op = "M", points = {{0, 0}} }}, {{ op = "L", points = {{64, 0}} }},
                            {{ op = "L", points = {{64, 64}} }}, {{ op = "L", points = {{0, 64}} }},
                            {{ op = "Z", points = {{}} }} }} }} }} }},
                    capture {{ window = "0xa11ce", width = 64, height = 64 }} }} }}"##,
                svg.display()
            ),
        ] {
            let root = resolved_surface(
                &lua,
                &format!("return panel {{ id = 'bar', width = 64, height = 64, child = {child} }}"),
                LogicalSize { width: 64.0, height: 64.0 },
            );
            let list = build(&root, 1.0, None);
            assert!(list.draws_any_of(std::slice::from_ref(&svg)), "SVG invalidation reaches nested masks");
            let mut sources = Vec::new();
            list.capture_nodes(&mut sources);
            let mut captures = CaptureCache::default();
            for source in sources {
                assert!(list.captures_any_of(&[source.node]));
                captures.set_target(source.node, source.target);
                captures.stage(
                    source.node,
                    PendingFrame {
                        has_alpha: true,
                        width: 64,
                        height: 64,
                        y_offset: 0,
                        pixels: [0, 0, 255, 255].repeat(64 * 64),
                        damage: vec![DamageRect::full(64, 64)],
                    },
                );
            }
            let regions = [PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 64 }];
            execute("svg", &mut painter, &mut images, &mut captures, &list, 1.0, (64.0, 64.0), &regions, None);
            let shot = painter.canvas_mut().screenshot().unwrap();
            let (pixels, ..) = shot.as_ref().to_contiguous_buf();
            let alpha: Vec<_> = pixels.iter().map(|px| px.a).collect();
            assert!(alpha.iter().filter(|&&a| a > 0).count() > 300);
            coverage.push(alpha);
        }
        assert_eq!(coverage[0], coverage[1]);
        assert_eq!(coverage[0], coverage[2]);
        assert_eq!(coverage[0], coverage[3], "path alpha and SVG text mask the captured window together");
        shaping.set_chain(&["Noto Sans Symbols 2".into()], &[]);
        assert!(!images.poll().is_empty(), "unchanged SVG paths still owe a repaint after fonts change");
    }

    /// A 64x64 solid SVG in `dir`.
    fn solid_svg(dir: &std::path::Path, name: &str, fill: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="{fill}"/></svg>"#
        );
        std::fs::write(&path, svg).unwrap();
        path
    }

    /// An `image`'s SVG rasterizes on a decode worker whatever `async` says, off the dispatch
    /// thread, and draws once it lands; an `icon`'s stays inline for a whole first frame (ADR-0387).
    #[test]
    fn an_svg_image_decodes_on_a_worker_and_an_svg_icon_inline() {
        let dir = tempfile::tempdir().unwrap();
        let (red, green) = (solid_svg(dir.path(), "red.svg", "red"), solid_svg(dir.path(), "green.svg", "lime"));
        let Some((_, mut painter)) = test_painter(64, 64) else { return };
        let root = |child: String| {
            let src = format!(r#"return panel {{ id = "bar", width = 64, height = 64, child = {child} }}"#);
            resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 64.0 })
        };
        let mut images = ImageCache::new();
        let image = root(format!(r#"image {{ width = 64, height = 64, source = "{}" }}"#, red.display()));
        paint_tree(&mut painter, &mut images, &image, 1.0);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (0, 0, 0, 0), "not rasterized in the frame");
        let deadline = Instant::now() + Duration::from_secs(5);
        while images.poll().is_empty() {
            assert!(Instant::now() < deadline, "the SVG decode never landed");
            std::thread::yield_now();
        }
        paint_tree(&mut painter, &mut images, &image, 1.0);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (255, 0, 0, 255), "drawn once landed");
        let icon = root(format!(r#"icon {{ name = "{}", size = 64 }}"#, green.display()));
        paint_tree(&mut painter, &mut ImageCache::new(), &icon, 1.0);
        assert_eq!(pixel_at(painter.canvas_mut(), 32, 32), (0, 255, 0, 255), "an icon draws in its first frame");
    }

    const RED: (u8, u8, u8, u8) = (255, 0, 0, 255);
    const BLUE: (u8, u8, u8, u8) = (0, 0, 255, 255);

    /// A `size` px PNG in `dir`, red in its top-left quarter and blue elsewhere.
    fn quarter_png(dir: &std::path::Path, size: u32) -> std::path::PathBuf {
        let path = dir.join(format!("quarter{size}.png"));
        let (red, blue) = (::image::Rgba([255, 0, 0, 255]), ::image::Rgba([0, 0, 255, 255]));
        let half = size / 2;
        ::image::RgbaImage::from_fn(size, size, |x, y| if x < half && y < half { red } else { blue })
            .save(&path)
            .unwrap();
        path
    }

    /// `child` in a 32 logical px panel painted at `scale`, read at buffer `points`.
    fn paint_scaled(
        images: &mut ImageCache,
        child: &str,
        scale: f32,
        points: &[(usize, usize)],
    ) -> Option<Vec<(u8, u8, u8, u8)>> {
        let edge = (32.0 * scale).ceil() as u32;
        let (_, mut painter) = test_painter(edge, edge)?;
        let src = format!(r#"return panel {{ id = "bar", width = 32, height = 32, child = {child} }}"#);
        let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 32.0, height: 32.0 });
        paint_tree(&mut painter, images, &root, scale);
        Some(pixels_at(painter.canvas_mut(), points))
    }

    fn tile(source: &std::path::Path, extra: &str) -> String {
        format!(r#"image {{ width = 32, height = 32, fit = "tile", source = "{}"{extra} }}"#, source.display())
    }

    /// A 10px tile is 10 logical px at any scale, fractional included, and repeats on both axes.
    #[test]
    fn a_tiled_image_repeats_at_its_own_size_in_logical_px() {
        let dir = tempfile::tempdir().unwrap();
        let source = quarter_png(dir.path(), 10);
        for scale in [2.0, 1.5] {
            // Mid-quarter in buffer px: red at 2.5, blue at 7.5, one tile on at 12.5.
            let at = |logical: f32| (logical * scale) as usize;
            let points = [
                (at(2.5), at(2.5)),
                (at(7.5), at(2.5)),
                (at(12.5), at(2.5)),
                (at(2.5), at(12.5)),
                (at(22.5), at(22.5)),
            ];
            let Some(px) = paint_scaled(&mut ImageCache::inline(), &tile(&source, ""), scale, &points) else { return };
            assert_eq!(px, [RED, BLUE, RED, RED, RED], "scale {scale}");
        }
    }

    /// A tiled cross: the shader stage repeats both endpoints and fades as a plain cross does, at
    /// the node's opacity throughout; without a stage the fallback still fills the box.
    #[test]
    fn a_tiled_image_crosses_over_its_whole_box() {
        let dir = tempfile::tempdir().unwrap();
        let solid = |name: &str, rgba: [u8; 4]| {
            let path = dir.path().join(name);
            ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba(rgba)).save(&path).unwrap();
            path
        };
        let (red, green) = (solid("red.png", [255, 0, 0, 255]), solid("green.png", [0, 255, 0, 255]));
        let Some((instance, mut painter)) = test_painter(64, 32) else { return };
        let src = format!(
            r#"return panel {{ id = "bar", width = 64, height = 32, child = image {{ width = 64, height = 32, opacity = 0.5, fit = "tile", source = "{}" }} }}"#,
            red.display()
        );
        let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 32.0 });
        let mut list = build(&root, 1.0, None);
        for cmd in &mut list.commands {
            if let Draw::Image { retained, dissolve, .. } = &mut cmd.draw {
                *retained = Some(green.display().to_string());
                *dissolve = Some(0.9);
            }
        }
        let gl = test_gl(&instance);
        let mut stage = image_shader::ShaderStage::default();
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 32 };
        for staged in [true, false] {
            let shaders = staged.then_some(Shaders { gl: &gl, stage: &mut stage });
            let (images, captures) = (&mut ImageCache::inline(), &mut CaptureCache::default());
            let _ = execute("test", &mut painter, images, captures, &list, 1.0, (64.0, 32.0), &[whole], shaders);
            let (.., alpha) = pixel_at(painter.canvas_mut(), 50, 20);
            match staged {
                true => assert!(alpha.abs_diff(128) <= 3, "the cross stays at the node's opacity, got {alpha}"),
                // Past the first tile, at the two-draw approximation's 1 - 0.5 * (1 - 0.45) (ADR-0186).
                false => assert!(alpha.abs_diff(185) <= 3, "the fallback fills past the first tile, got {alpha}"),
            }
        }
    }

    #[test]
    fn an_image_radius_rounds_the_picture_and_takes_a_table_per_corner() {
        let dir = tempfile::tempdir().unwrap();
        let svg = solid_svg(dir.path(), "red.svg", "red");
        let image = |radius: &str| {
            format!(r#"image {{ width = "fill", height = "fill", source = "{}", radius = {radius} }}"#, svg.display())
        };
        let red = (255, 0, 0, 255);
        let Some(px) = paint_points(&image("16"), &[(1, 1), (62, 62), (32, 32)]) else { return };
        assert_eq!(px, [(0, 0, 0, 0), (0, 0, 0, 0), red]);
        let Some(px) = paint_points(&image("{ top_left = 16 }"), &[(1, 1), (62, 1), (62, 62)]) else { return };
        assert_eq!(px, [(0, 0, 0, 0), red, red]);
    }

    /// The cross runs in the shader stage, which rounds by `mantle_radii` over `mantle_round`, the
    /// fitted picture under `contain`, as the plain fill does.
    #[test]
    fn an_image_radius_rounds_a_shader_cross_too() {
        let dir = tempfile::tempdir().unwrap();
        let (red, green) = (solid_svg(dir.path(), "red.svg", "red"), solid_svg(dir.path(), "green.svg", "lime"));
        let Some((instance, mut painter)) = test_painter(64, 32) else { return };
        // `contain` puts the square picture at x 16..48: its own corner, not the box's, is rounded.
        for (fit, corner, centre) in [("cover", (1, 1), (32, 16)), ("contain", (17, 1), (32, 16))] {
            let src = format!(
                r#"return panel {{ id = "bar", width = 64, height = 32, child = image {{ width = 64, height = 32, radius = 12, fit = "{fit}", source = "{}" }} }}"#,
                red.display()
            );
            let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 32.0 });
            let mut list = build(&root, 1.0, None);
            for cmd in &mut list.commands {
                if let Draw::Image { retained, dissolve, .. } = &mut cmd.draw {
                    *retained = Some(green.display().to_string());
                    *dissolve = Some(0.0);
                }
            }
            let gl = test_gl(&instance);
            let mut stage = image_shader::ShaderStage::default();
            let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
            let (images, captures) = (&mut ImageCache::inline(), &mut CaptureCache::default());
            let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 32 };
            let _ = execute("test", &mut painter, images, captures, &list, 1.0, (64.0, 32.0), &[whole], shaders);
            let canvas = painter.canvas_mut();
            assert_eq!(pixel_at(canvas, corner.0, corner.1), (0, 0, 0, 0), "{fit} corner");
            assert_eq!(pixel_at(canvas, centre.0, centre.1), (0, 255, 0, 255), "{fit} centre");
        }
    }

    /// A `window` or `popup` root paints its own box like a `panel` root; a `lock` root, sized by
    /// the output it covers, fills it to the corner.
    #[test]
    fn a_window_popup_or_lock_root_paints_its_own_background() {
        let Some((_, mut painter)) = test_painter(64, 64) else { return };

        for (kind, size, colour, expected) in [
            ("window", "width = 64, height = 64, ", "#FF0000FF", (255, 0, 0, 255)),
            ("popup", "width = 64, height = 64, ", "#0000FFFF", (0, 0, 255, 255)),
            ("lock", "", "#00FF00FF", (0, 255, 0, 255)),
        ] {
            let lua = Lua::new();
            let root = resolved_surface(
                &lua,
                &format!(r#"return {kind} {{ id = "bar", {size}background = "{colour}" }}"#),
                LogicalSize { width: 64.0, height: 64.0 },
            );
            paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);
            for (x, y) in [(32, 32), (1, 1)] {
                assert_eq!(pixel_at(painter.canvas_mut(), x, y), expected, "a `{kind}` root at ({x}, {y})");
            }
        }
    }

    /// The focused empty field's caret bar at 1x: `caret` sets its colour, width, height (a
    /// fraction of the 24 px line) and corner radius, centred on the line.
    #[test]
    fn the_caret_draws_the_width_height_radius_and_colour_the_caret_table_sets() {
        use super::super::FieldFocus;
        let Some((_, mut painter)) = test_painter(80, 60) else { return };
        // The field's line is rows 20..44; a 0.5 height bar is rows 26..38, starting at x = 20.
        let root = resolved_surface(
            &Lua::new(),
            r##"return panel { id = "bar", width = 80, height = 60, padding = 20,
                child = textfield { width = 40, font_size = 20, on_change = function(text) end,
                    caret = { color = "#FF0000FF", width = 6, height = 0.5, radius = 3 } } }"##,
            LogicalSize { width: 80.0, height: 60.0 },
        );
        let focus = FieldFocus::Plain { id: root.children[0].id, text: "", caret: Some((0, 0, false)), caret_on: true };
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 80, y1: 60 };
        let mut captures = CaptureCache::default();
        let list = build(&root, 1.0, Some(&focus));
        let _ = execute(
            "test",
            &mut painter,
            &mut ImageCache::new(),
            &mut captures,
            &list,
            1.0,
            (80.0, 60.0),
            &[whole],
            None,
        );

        let mut red = |x, y| pixel_at(painter.canvas_mut(), x, y) == (255, 0, 0, 255);
        assert!(red(22, 32), "the bar's body is the caret colour");
        assert!(!red(27, 32), "past `width` = 6");
        assert!(!red(22, 24), "above the half-height bar");
        assert!(!red(22, 40), "below it");
        assert!(!red(20, 26), "the corner is rounded off by `radius`");
    }

    #[test]
    fn a_selection_paints_its_background_and_recolours_the_selected_glyphs() {
        let src = r##"return panel { id = "bar", width = 120, height = 64, child = textfield { width = 120, font_size = 40,
            on_change = function(text) end, selection = { background = "#FF0000", foreground = "#0000FF" } } }"##;
        let points: Vec<_> = (0..64).flat_map(|y| (0..120).map(move |x| (x, y))).collect();
        let Some(px) = paint_with_selection(src, (120, 64), &points, Some("MMM"), None) else { return };
        let near = |p: &(u8, u8, u8, u8), c: [u8; 3]| [p.0, p.1, p.2].iter().zip(c).all(|(a, b)| a.abs_diff(b) <= 3);
        assert!(near(&px[2 * 120 + 2], [255, 0, 0]), "highlight above the glyphs: {:?}", px[2 * 120 + 2]);
        assert!(px.iter().any(|p| near(p, [0, 0, 255])), "no selected glyph pixel took the foreground");
    }

    /// #216: femtovg drops the paint's alpha for a colour glyph, so an emoji kept full strength in a
    /// faded text. Every pixel is the full-opacity one times the opacity, the plain glyph's and
    /// underline's too, and only a faded colour glyph takes an offscreen.
    #[test]
    fn opacity_fades_a_colour_glyph_and_the_text_around_it_once() {
        let Some(instance) = init_headless_egl(320, 160) else { return };
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let shaping = ShapingHandle::spawn_with(Some(fixtures.join("shots/fonts/fonts.conf")));
        let emoji =
            ["shots/fonts/split/ColorEmoji-2764-200D-1F600.ttf", "colr/fire.ttf"].map(|file| fixtures.join(file));
        shaping.set_chain(&["Noto Sans".into()], &emoji);
        // `S` is the subtree's opacity; `focus` selects the whole field, with the caret shown or
        // not. Also returns the count and bytes of the offscreens the paint used.
        let paint = |child: &str, opacity: f32, scale: f32, focus: Option<bool>| {
            let mut painter = text_painter(&instance, &shaping, 320, 160).expect("a second painter on this context");
            let child = child.replace('S', &format!("{opacity:.2}"));
            let src = format!(r#"return panel {{ id = "bar", width = 160, height = 80, child = {child} }}"#);
            let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 160.0, height: 80.0 });
            let (id, text, caret) = (root.children[0].id, "M😀", Some((0, "M😀".len(), false)));
            let focus = focus.map(|caret_on| super::super::FieldFocus::Plain { id, text, caret, caret_on });
            let whole = PhysicalRect { x0: 0, y0: 0, x1: 320, y1: 160 };
            let (list, images) = (build(&root, scale, focus.as_ref()), &mut ImageCache::new());
            let captures = &mut CaptureCache::default();
            let _ = execute("test", &mut painter, images, captures, &list, scale, (320.0, 160.0), &[whole], None);
            let shot = painter.canvas_mut().screenshot().expect("screenshot");
            let (pooled, bytes, ..) = painter.census();
            (shot.pixels().map(|p| [p.r, p.g, p.b, p.a]).collect::<Vec<_>>(), (pooled, bytes))
        };
        // The full-opacity pixels, once those at each opacity are shown to be them times it.
        let fades = |child: &str, times: i32, scale: f32| {
            let (full, _) = paint(child, 1.0, scale, None);
            for opacity in [0.0, 0.5, 0.75] {
                let (faded, _) = paint(child, opacity, scale, None);
                let off = |(px, full): (&[u8; 4], &[u8; 4])| {
                    (0..4)
                        .map(|c| (f32::from(px[c]) - f32::from(full[c]) * opacity.powi(times)).abs())
                        .fold(0.0, f32::max)
                };
                let worst = faded.iter().zip(&full).map(off).fold(0.0, f32::max);
                assert!(worst <= if opacity == 0.0 { 0.0 } else { 3.0 }, "{child} at {opacity}: off by {worst}");
            }
            full
        };
        // 52 tall, so `scale = 1.5` about the centre moves the glyphs by whole pixels.
        let emoji = r##"width = 100, height = 52, font_size = 32, foreground = "#FFFFFF",
            content = { { text = "M", underline = true }, { text = "😀" } }"##;
        let clear = emoji.replace("#FFFFFF", "#FFFFFF00");
        let colr = emoji.replace('😀', "🔥");
        let long = r#"text { opacity = S, margin = { left = 10, top = 30 }, content = "MMMM😀😀", font_size = 16 }"#;
        for (child, times, scale) in [
            (format!("text {{ opacity = S, {emoji} }}"), 1, 1.0),
            (format!("rect {{ opacity = S, children = {{ text {{ {emoji} }} }} }}"), 1, 1.0),
            (format!("rect {{ opacity = S, children = {{ text {{ opacity = S, {emoji} }} }} }}"), 2, 1.0),
            (format!("text {{ opacity = S, {clear} }}"), 1, 1.0),
            (format!("text {{ opacity = S, {colr} }}"), 1, 1.0),
            (format!("rect {{ opacity = S, scale = 1.5, children = {{ text {{ {emoji} }} }} }}"), 1, 1.0),
            (format!("rect {{ opacity = S, rotate = 20, children = {{ text {{ {emoji} }} }} }}"), 1, 1.0),
            (
                format!(
                    r#"rect {{ opacity = S, radius = 9, clip = "rounded", translate = {{ x = 7, y = 5 }}, children = {{
                    text {{ {emoji} }} }} }}"#
                ),
                1,
                1.0,
            ),
            (r#"textfield { opacity = S, width = 100, font_size = 32, placeholder = "M😀" }"#.into(), 1, 1.0),
            (long.into(), 1, 2.0),
        ] {
            let full = fades(&child, times, scale);
            let coloured = full.iter().filter(|px| px[3] > 200 && px[0].abs_diff(px[2]) > 60).count();
            assert!(coloured > 100, "{child}: no colour glyph drawn");
            let plain = full.iter().filter(|px| px[3] == 255 && px[0] == px[2]).count();
            assert_eq!(plain > 20, !child.contains("#FFFFFF00"), "{child}: {plain} plain pixels");
        }
        // Past 92 px femtovg fills the outline in the text's colour instead.
        let outline =
            fades(r##"text { opacity = S, content = "🔥", font_size = 100, foreground = "#0000FF" }"##, 1, 1.0);
        assert!(outline.contains(&[0, 0, 255, 255]), "drawn in the foreground");

        // The highlight behind selected text fades once beside the emoji too.
        let field = r##"textfield { opacity = S, width = 100, height = 60, font_size = 32,
            on_change = function(text) end, selection = { background = "#FF0000" },
            caret = { color = "#00FF00", width = 4 } }"##;
        let ((full, _), (half, (pooled, _))) =
            (paint(field, 1.0, 1.0, Some(false)), paint(field, 0.5, 1.0, Some(false)));
        let highlight: Vec<_> = full.iter().zip(&half).filter(|(full, _)| **full == [255, 0, 0, 255]).collect();
        assert!(highlight.len() > 100 && pooled == 1, "{} highlight pixels, {pooled} offscreens", highlight.len());
        assert!(highlight.iter().all(|(_, px)| px[0].abs_diff(128) <= 1 && px[1] == 0), "the highlight fades once");
        let (full, half) = (paint(field, 1.0, 1.0, Some(true)).0, paint(field, 0.5, 1.0, Some(true)).0);
        let caret: Vec<_> = full.iter().zip(&half).filter(|(full, _)| **full == [0, 255, 0, 255]).collect();
        assert!(caret.len() > 20, "{} caret pixels", caret.len());
        assert!(caret.iter().all(|(_, px)| px[1].abs_diff(128) <= 1), "the caret fades once: {:?}", caret[0]);

        let used = |child: &str, opacity| paint(child, opacity, 2.0, None).1;
        let plain = long.replace('😀', "");
        assert_eq!([(plain.as_str(), 0.5), (long, 1.0), (long, 0.0)].map(|(child, at)| used(child, at).0), [0, 0, 0]);
        // Two 40 px glyphs and an em either side, in 64 px steps: the plain ones stay outside.
        assert_eq!(used(long, 0.5), (1, 192 * 128 * 4), "one offscreen, the size of the emoji");
    }

    /// femtovg fills an outline under rotate, skew or non-uniform scale ~0.5 px fat per edge,
    /// so a glyph drew 1.3-1.7x its ink.
    #[test]
    fn transformed_text_keeps_the_ink_of_upright_text() {
        let Some(instance) = init_headless_egl(100, 100) else { return };
        let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/shots/fonts/fonts.conf");
        let shaping = ShapingHandle::spawn_with(Some(config));
        shaping.set_chain(&["Noto Sans".into()], &[]);
        let Some(mut painter) = text_painter(&instance, &shaping, 100, 100) else { return };
        let mut ink = |transform: &str| {
            let src = format!(
                r##"return panel {{ id = "bar", width = 100, height = 100, padding = 30, child = rect {{ width = 40,
                height = 40, {transform}, children = {{ text {{ content = "4", font_size = 50, font_weight = 600,
                foreground = "#FFFFFFFF" }} }} }} }}"##
            );
            let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 100.0, height: 100.0 });
            painter.canvas_mut().clear_rect(0, 0, 100, 100, femtovg::Color::rgba(0, 0, 0, 0));
            paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);
            let image = painter.canvas_mut().screenshot().expect("screenshot");
            image.pixels().map(|p| f32::from(p.a) / 255.0).sum::<f32>()
        };
        let upright = ink("rotate = 0");
        // The last shares a pooled size class with the raster kept at scale 1, and must not reuse it.
        let cases =
            [("rotate = 20", 1.0), ("rotate = 45", 1.0), ("rotate = 90", 1.0), ("scale = { x = 1.5, y = 0.667 }", 1.0)];
        for (transform, area) in cases.into_iter().chain([("rotate = 20, scale = 0.9", 0.81)]) {
            let turned = ink(transform);
            assert!((turned / upright / area - 1.0).abs() < 0.1, "{transform}: ink {turned} against upright {upright}");
        }
    }

    /// A transformed text raster takes a pooled target whose slack still holds an earlier paint's
    /// pixels; the composite samples past the used edge, so the slack must be cleared (ADR-0425).
    #[test]
    fn a_rotated_text_raster_shows_nothing_of_its_pooled_targets_past_contents() {
        let Some((_instance, mut painter)) = test_painter(100, 100) else { return };
        let classes = [64, 128, 192, 256, 320];
        let stale: Vec<_> = classes
            .iter()
            .flat_map(|&w| classes.map(|h| (w, h)))
            .filter_map(|size| Some((painter.allocate_scratch(size)?, size)))
            .collect();
        for &(image, size) in &stale {
            let canvas = painter.canvas_mut();
            draw_into(canvas, image, None);
            canvas.clear_rect(0, 0, size.0 as u32, size.1 as u32, Color::rgbf(1.0, 0.0, 0.0));
            canvas.restore();
        }
        // `restore` keeps the render target: without this the clears below hit the last stale
        // target and the pbuffer keeps whatever memory the driver handed it.
        painter.canvas_mut().set_render_target(RenderTarget::Screen);
        flush(painter.canvas_mut());
        painter.recycle_scratch("test", stale);
        let src = r##"return panel { id = "bar", width = 100, height = 100, padding = 30, child = rect { width = 40,
            height = 40, rotate = 45, children = { text { content = "4", font_size = 50,
            foreground = "#FFFFFFFF" } } } }"##;
        let root = resolved_surface(&Lua::new(), src, LogicalSize { width: 100.0, height: 100.0 });
        painter.canvas_mut().clear_rect(0, 0, 100, 100, Color::rgba(0, 0, 0, 0));
        paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);
        let image = painter.canvas_mut().screenshot().expect("screenshot");
        let red = image.pixels().filter(|p| i32::from(p.r) > i32::from(p.g) + 8).count();
        assert_eq!(red, 0, "pixels took the pooled target's red");
        // The kept raster is a pooled target: a 64 px class larger than what the text used.
        let list = build(&root, 1.0, None);
        let Draw::Transformed { commands, .. } = &list.commands[1].draw else { panic!("{:?}", list.commands) };
        let ((_, image), _, used) = painter.layer("test", &commands[1]).expect("the rotated text is kept");
        let size = painter.canvas_mut().image_size(image).expect("kept image");
        assert!(size.0 % 64 == 0 && size.1 % 64 == 0 && size != used, "{size:?} for {used:?}");
    }

    /// ADR-0427: a box painting a gradient femtovg rebuilds each flush draws directly on its first
    /// paint and from a kept raster of its clip once it repeats. The raster matches the direct draw
    /// within two colour steps except at a few stripe-edge pixels, whether made on a full paint or a
    /// partial one; a hit matches the miss exactly; a box its parent cuts keeps a raster of the cut
    /// alone; a two-stop gradient and a rotated box keep nothing.
    #[test]
    fn a_multi_stop_gradient_box_draws_from_a_kept_raster_of_its_clip() {
        let Some((_instance, mut painter)) = test_painter(120, 100) else { return };
        const STRIPES: &str = r##"local stripes = {}
            for k = 1, 6 do
                local color = k % 2 == 0 and "#F38BA8AA" or "#89B4FA55"
                stripes[#stripes + 1] = { (k - 1) / 6, color }
                stripes[#stripes + 1] = { k / 6, color }
            end"##;
        let src = format!(
            r##"{STRIPES}
            return panel {{ id = "bar", width = 120, height = 100, background = "#202030", child = column {{
              padding = 5.5, spacing = 4, children = {{
                rect {{ width = 60.5, height = 30, radius = 9, border_width = 2,
                  border_color = {{ gradient = "conic", stops = {{ {{ 0, "#CBA6F7" }}, {{ 0.5, "#89B4FA" }}, {{ 1, "#CBA6F7" }} }} }},
                  background = {{ {{ gradient = "linear", angle = 45, stops = stripes }}, "#31324480" }} }},
                rect {{ width = 40, height = 20, clip = "box", children = {{
                  rect {{ width = 80, height = 20, background = {{ {{ gradient = "radial", stops = stripes }} }} }} }} }},
                rect {{ width = 40, height = 10, background = {{ {{ gradient = "linear", stops = {{ {{ 0, "#F38BA8" }}, {{ 1, "#89B4FA" }} }} }} }} }},
              }} }} }}"##
        );
        let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 120.0, height: 100.0 });
        let list = build(&root, 1.0, None);
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 120, y1: 100 };
        let (mut images, mut captures) = (ImageCache::new(), CaptureCache::default());
        let mut paint = |painter: &mut TextPainter, list: &DisplayList, region: PhysicalRect| {
            painter.canvas_mut().clear_rect(0, 0, 120, 100, Color::rgba(0, 0, 0, 0));
            execute("test", painter, &mut images, &mut captures, list, 1.0, (120.0, 100.0), &[region], None);
            painter.canvas_mut().screenshot().expect("screenshot")
        };
        let gradients: Vec<_> = list
            .commands
            .iter()
            .filter(|command| matches!(&command.draw, Draw::Box { background, .. } if background.iter().any(|fill| matches!(fill, node::Fill::Gradient(_)))))
            .collect();
        assert_eq!(gradients.len(), 3, "{:?}", list.commands);
        let kept = |painter: &TextPainter| {
            gradients.iter().map(|command| painter.layer("test", command).map(|(.., used)| used)).collect::<Vec<_>>()
        };

        let direct = paint(&mut painter, &list, whole);
        assert_eq!(kept(&painter), [None, None, None], "a first paint draws directly");
        let missed = paint(&mut painter, &list, whole);
        let cut = effects::rect_size(gradients[1].clip);
        assert_eq!(cut, (41, 21), "the raster holds the cut, not the 80 px box");
        assert_eq!(kept(&painter), [Some(effects::rect_size(gradients[0].clip)), Some(cut), None]);
        assert!(painter.layer("test", &list.commands[0]).is_none(), "a solid box draws directly");
        assert!(paint(&mut painter, &list, whole) == missed, "a hit draws the miss");
        // A list without the boxes retires them; a partial paint then rasters each whole.
        paint(&mut painter, &DisplayList::default(), whole);
        paint(&mut painter, &list, PhysicalRect { x0: 0, y0: 0, x1: 30, y1: 100 });
        paint(&mut painter, &list, PhysicalRect { x0: 0, y0: 0, x1: 30, y1: 100 });
        assert!(paint(&mut painter, &list, whole) == missed, "a raster made on a partial paint");

        let off: Vec<u8> = direct
            .pixels()
            .zip(missed.pixels())
            .map(|(a, b)| a.r.abs_diff(b.r).max(a.g.abs_diff(b.g)).max(a.b.abs_diff(b.b)).max(a.a.abs_diff(b.a)))
            .collect();
        // The dither follows the target's pixels, and a translucent layer rounds once more in the
        // raster: two steps at most. Where a stripe ends, the driver samples the gradient a little
        // differently in the raster: NVIDIA stays within two, Mesa (iris and llvmpipe) puts 24 of
        // these 12,000 pixels up to 5 off. A raster drawn one pixel off puts 480 past 2, worst 170.
        let far = off.iter().filter(|&&off| off > 2).count();
        let worst = off.iter().copied().max().unwrap_or(0);
        assert!(
            far <= off.len() / 100 && worst <= 16,
            "kept raster off the direct draw: {far} pixels past 2, worst {worst}"
        );

        let rotated = format!(
            r##"{STRIPES}
            return panel {{ id = "bar", width = 120, height = 100, child = rect {{ width = 40, height = 20, rotate = 10,
              background = {{ {{ gradient = "linear", stops = stripes }} }} }} }}"##
        );
        let root = resolved_surface(&Lua::new(), &rotated, LogicalSize { width: 120.0, height: 100.0 });
        let list = build(&root, 1.0, None);
        paint(&mut painter, &list, whole);
        paint(&mut painter, &list, whole);
        let Draw::Transformed { commands, .. } = &list.commands[1].draw else { panic!("{:?}", list.commands) };
        assert!(painter.layer("test", &commands[0]).is_none(), "a rotated box draws directly");
    }

    /// The face the first glyph of "hello" is shaped in: in `family`, or the declared chain.
    fn first_face(shaping: &ShapingHandle, family: Option<&str>) -> fontdb::ID {
        shaping
            .shape_glyphs(ShapeRequest {
                letter_spacing: 0.0,
                font_weight: 400.0,
                italic: false,
                variations: Default::default(),
                text: "hello".into(),
                font_size: 20.0,
                line_height: 20.0 * 1.2,
                max_width: None,
                runs: Vec::new(),
                font: family.map(std::sync::Arc::from),
            })
            .shaped[0]
            .glyphs[0]
            .face
    }

    /// Layout looks up what a text lacks. Painting it later looks up nothing more, not even what a full
    /// queue (1024) turned away: a key is what first paints a `mask_slots` slot, and a face landing runs Lua.
    #[test]
    fn painting_a_text_looks_no_codepoint_up() {
        let Some(instance) = init_headless_egl(400, 60) else { return };
        let looked_up = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&looked_up);
        let Some((shaping, open)) = crate::text::shaping::tests::gated_shots_fixture(move |ch| {
            seen.lock().unwrap().push(ch);
            None
        }) else {
            return;
        };
        let text = |range: std::ops::Range<u32>| range.map(|ch| char::from_u32(ch).unwrap()).collect::<String>();
        let src = format!(
            r#"return panel {{ id = "bar", width = 400, height = 60, child = text {{ content = "{}" }} }}"#,
            text(0x10_0000..0x10_0000 + 1124)
        );
        let root = resolved_surface(&Lua::new(), &src, LogicalSize { width: 400.0, height: 60.0 });
        let Some(crate::layout::node::PaintStyle::Text { content, face, .. }) = &root.children[0].paint else {
            panic!()
        };
        shaping.shape(face.request(content.to_string(), None, Vec::new()));
        drop(open);
        let looked = || looked_up.lock().unwrap().clone();
        crate::lua::calls::poll_until(|| (), || looked().len() >= 1024);
        let laid_out = looked().len();
        let mut painter = text_painter(&instance, &shaping, 400, 60).unwrap();
        paint_tree(&mut painter, &mut ImageCache::inline(), &root, 1.0);
        // A field's text is typed after its layout, so its paint does look it up.
        let src = r#"return panel { id = "bar", width = 400, height = 60, child = textfield { width = 400, placeholder = "\u{10FFFD}" } }"#;
        let field = resolved_surface(&Lua::new(), src, LogicalSize { width: 400.0, height: 60.0 });
        paint_tree(&mut painter, &mut ImageCache::inline(), &field, 1.0);
        crate::lua::calls::poll_until(|| (), || looked().last() == Some(&'\u{10_FFFD}'));
        assert_eq!(looked().len(), laid_out + 1, "the paint looked codepoints up");
    }

    /// A family first named after the painter was built reaches femtovg through `sync`, and every
    /// sync keeps the ids it already minted: `add_shared_font_with_index` never dedups, so
    /// re-adding a face would strand its old `Font` and change its id.
    #[test]
    fn a_family_named_later_reaches_femtovg_through_sync_and_held_faces_keep_their_ids() {
        let Some(instance) = init_headless_egl(400, 60) else { return };
        let (declared, named) = ("Noto Sans", "Noto Sans Mono");
        if !crate::text::fonts::fc_match_available()
            || !crate::text::fonts::fc_lists(declared)
            || !crate::text::fonts::fc_lists(named)
        {
            eprintln!("skip: need two installed families to tell apart");
            return;
        }
        let shaping = ShapingHandle::spawn();
        shaping.set_chain(&[declared.to_string()], &[]);
        let Some(mut painter) = text_painter(&instance, &shaping, 400, 60) else { return };
        let declared_face = first_face(&shaping, None);
        let declared_id = painter.font_id(declared_face);
        assert!(declared_id.is_some(), "the declared face is registered from the start");

        // What a text node does: measure first, which is what resolves the family.
        let named_face = first_face(&shaping, Some(named));
        assert_eq!(painter.font_id(named_face), None, "the painter was built before the family loaded");
        assert_ne!(shaping.font_generation(), painter.font_generation(), "the painter should now be behind");
        painter.sync();
        let named_id = painter.font_id(named_face);
        assert!(named_id.is_some(), "the named family's face should now be drawable");
        assert_eq!(painter.font_generation(), shaping.font_generation());
        assert_eq!(painter.font_id(declared_face), declared_id);

        // Remaps a generic, here to the loaded mono face: a bump that may add no face.
        shaping.ensure_family(&std::sync::Arc::from("monospace"));
        assert_ne!(shaping.font_generation(), painter.font_generation(), "the second sync must not be a no-op");
        painter.sync();
        assert_eq!(painter.font_id(declared_face), declared_id);
        assert_eq!(painter.font_id(named_face), named_id);
    }

    /// A name nothing on the system answers shapes in the declared chain, whose faces the painter
    /// holds -- a typo draws the text in the wrong face, never as nothing.
    #[test]
    fn a_family_nothing_answers_shapes_in_a_face_the_painter_holds() {
        let Some(instance) = init_headless_egl(400, 60) else { return };
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 400, 60) else { return };
        let face = first_face(&shaping, Some("ZZ No Such Family 9184"));
        painter.sync();
        assert_eq!(face, first_face(&shaping, None), "the declared chain's face, not an arbitrary one");
        assert!(painter.font_id(face).is_some());
    }

    /// Summed green channel of one `text` node's ink, a proxy for how much of the glyph is drawn.
    fn ink(painter: &mut TextPainter, lua: &Lua, text: &str) -> f32 {
        let root = resolved_surface(
            lua,
            &format!(
                r##"return panel {{ id = "bar", width = 240, height = 40, background = "#000000FF", child = text {{
                    font_size = 24, foreground = "#FFFFFFFF", {text} }} }}"##
            ),
            LogicalSize { width: 240.0, height: 40.0 },
        );
        paint_tree(painter, &mut ImageCache::new(), &root, 1.0);
        let points: Vec<_> = (0..40).flat_map(|y| (0..240).map(move |x| (x, y))).collect();
        pixels_at(painter.canvas_mut(), &points).iter().map(|px| u32::from(px.1)).sum::<u32>() as f32
    }

    /// A variable family ships bold as one file's `wght` axis: Parley shapes a bold run at 700,
    /// so paint must draw that instance, not the file's default, or bold spacing holds regular ink.
    #[test]
    fn a_bold_run_in_a_variable_family_draws_the_bold_instance() {
        let Some(instance) = init_headless_egl(240, 40) else { return };
        let lua = Lua::new();
        let shaping = ShapingHandle::spawn_variable_fixture();
        let Some(mut painter) = text_painter(&instance, &shaping, 240, 40) else { return };
        let mut word = |bold| {
            let content = format!(r#"font = "Inter Variable", content = {{ {{ text = "Mantle", bold = {bold} }} }}"#);
            ink(&mut painter, &lua, &content)
        };
        let (regular, bold) = (word(false), word(true));
        assert!(bold > regular * 1.2, "bold ink {bold} should clearly exceed regular ink {regular}");
    }

    /// A `clip = "box"` container clips its children just as much as a `text` node clips its
    /// glyphs. A `row` whose children overflow is the same defect as an overflowing `text`, not a
    /// separate case. This is the non-text half of that claim: a child rect explicitly larger than
    /// its parent must not paint past the parent's own box.
    #[test]
    fn an_oversized_child_rect_is_clipped_to_its_parents_box() {
        let lua = Lua::new();
        let Some((_, mut painter)) = test_painter(80, 80) else { return };

        let root = resolved_surface(
            &lua,
            r##"return panel { id = "bar", width = 80, height = 80, background = "#FF00FFFF", padding = { top = 10, left = 10 }, child = rect {
                width = 30, height = 30, background = "#000000FF", clip = "box", children = {
                    rect { background = "#00FF00FF", width = 60, height = 60 },
                } } }"##,
            LogicalSize { width: 80.0, height: 80.0 },
        );
        paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);

        assert_eq!(pixel_at(painter.canvas_mut(), 15, 15), (0, 255, 0, 255));
        assert_eq!(pixel_at(painter.canvas_mut(), 50, 50), (255, 0, 255, 255));
    }

    /// ADR-0149: `scale` paints a node bigger without moving its layout box. A 16px white square
    /// centred in a 64x48 black panel, scaled 2x, covers 32px around the same centre.
    #[test]
    fn a_scaled_node_paints_about_its_origin_and_its_layout_box_is_unchanged() {
        let lua = Lua::new();
        let Some((_, mut painter)) = test_painter(64, 48) else { return };
        let root = resolved_surface(
            &lua,
            r##"return panel { id = "bar", width = 64, height = 48, background = "#000000ff", child = rect {
                width = 16, height = 16, margin = { left = 24, top = 16 }, background = "#ffffffff", scale = 2 } }"##,
            LogicalSize { width: 64.0, height: 48.0 },
        );
        assert_eq!(root.children[0].rect.width, 16.0, "the solver never sees the scale");
        assert_eq!(root.children[0].transform.scale, (2.0, 2.0));
        paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);
        let canvas = painter.canvas_mut();
        assert_eq!(pixel_at(canvas, 18, 10), (255, 255, 255, 255), "inside the painted 16..48 x 8..40 box");
        assert_eq!(pixel_at(canvas, 45, 38), (255, 255, 255, 255));
        assert_eq!(pixel_at(canvas, 12, 10), (0, 0, 0, 255), "outside it");
        assert_eq!(pixel_at(canvas, 32, 24), (255, 255, 255, 255), "the centre stays put");
    }

    /// Paints the surface `src` at `size` through [`execute`] with a GL context, which a shader
    /// quad and a backdrop need, and reads back `points`.
    pub(super) fn paint_with_gl(
        src: &str,
        size: (u32, u32),
        points: &[(usize, usize)],
    ) -> Option<Vec<(u8, u8, u8, u8)>> {
        paint_with_selection(src, size, points, None, None)
    }

    /// [`paint_with_gl`] with the root's first child, a `textfield`, focused on `selected` text
    /// selected whole, and the painter's textures capped at `cap` px a side.
    pub(super) fn paint_with_selection(
        src: &str,
        size: (u32, u32),
        points: &[(usize, usize)],
        selected: Option<&str>,
        cap: Option<usize>,
    ) -> Option<Vec<(u8, u8, u8, u8)>> {
        let (instance, mut painter) = test_painter(size.0, size.1)?;
        cap.into_iter().for_each(|cap| painter.cap_texture(cap));
        let root = resolved_surface(&Lua::new(), src, LogicalSize { width: size.0 as f32, height: size.1 as f32 });
        let gl = test_gl(&instance);
        let mut stage = image_shader::ShaderStage::default();
        let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
        let focus = selected.map(|text| super::super::FieldFocus::Plain {
            id: root.children[0].id,
            text,
            caret: Some((0, text.len(), false)),
            caret_on: false,
        });
        let list = build(&root, 1.0, focus.as_ref());
        let (target, whole) =
            ((size.0 as f32, size.1 as f32), PhysicalRect { x0: 0, y0: 0, x1: size.0 as i32, y1: size.1 as i32 });
        let (images, captures) = (&mut ImageCache::inline(), &mut CaptureCache::default());
        let _ = execute("test", &mut painter, images, captures, &list, 1.0, target, &[whole], shaders);
        Some(pixels_at(painter.canvas_mut(), points))
    }

    /// Paints `after` whole on one 96x64 pbuffer, and `before` whole then `after` in `region` on
    /// another, and asserts the second matches the first inside `region` and `before` outside it.
    pub(super) fn assert_partial_repaint_matches(before: &DisplayList, after: &DisplayList, regions: &[PhysicalRect]) {
        let Some((instance, display, context, _, partial)) = init_headless_egl_two_surfaces(96, 64) else { return };
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 96, 64) else { return };
        let gl = test_gl(&instance);
        let mut stage = image_shader::ShaderStage::default();
        let mut paint = |painter: &mut TextPainter, list: &DisplayList, regions: &[PhysicalRect]| {
            let (images, captures) = (&mut ImageCache::new(), &mut CaptureCache::default());
            let shaders = Some(Shaders { gl: &gl, stage: &mut stage });
            let _ = execute("test", painter, images, captures, list, 1.0, (96.0, 64.0), regions, shaders);
            painter.canvas_mut().screenshot().expect("screenshot reads back the pbuffer's own framebuffer")
        };
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 96, y1: 64 };
        let expected = paint(&mut painter, after, &[whole]);
        instance
            .make_current(display, Some(partial), Some(partial), Some(context))
            .expect("switching the draw surface");
        let previous = paint(&mut painter, before, &[whole]);
        let repainted = paint(&mut painter, after, regions);
        for (x, y) in (0..64usize).flat_map(|y| (0..96usize).map(move |x| (x, y))) {
            let (x_, y_) = (x as i32, y as i32);
            let inside = regions.iter().any(|r| (r.x0..r.x1).contains(&x_) && (r.y0..r.y1).contains(&y_));
            let want = if inside { expected[(x, y)] } else { previous[(x, y)] };
            assert_eq!(repainted[(x, y)], want, "({x}, {y}), inside the region: {inside}");
        }
    }

    pub(super) fn surface_96x64(src: &str) -> DisplayList {
        build(&resolved_surface(&Lua::new(), src, LogicalSize { width: 96.0, height: 64.0 }), 1.0, None)
    }

    /// ADR-0258. A partial repaint rewrites its region alone: through a masked group, a shader quad
    /// and a blurred box it cuts across, it matches a whole paint, and outside it the last frame
    /// stays.
    #[test]
    fn a_partial_repaint_matches_a_whole_one_inside_its_region_and_keeps_the_last_frame_outside() {
        let dir = tempfile::tempdir().unwrap();
        let frag = dir.path().join("tint.frag");
        std::fs::write(&frag, "uniform vec4 tint; void main() { fragColor = tint; }").unwrap();
        let list = |ground: &str, corner: &str, tint: &str| {
            surface_96x64(&format!(
                r##"return panel {{ id = "bar", width = 96, height = 64, background = "{ground}", padding = 8,
                    child = row {{ spacing = 8, children = {{
                        rect {{ width = 24, height = 48, background = "#FF0000FF", mask = {{ gradient = "linear",
                            angle = 90, stops = {{ {{ 0, "#FFFFFFFF" }}, {{ 1, "#FFFFFF40" }} }} }},
                            children = {{ rect {{ width = 16, height = 16, background = "{corner}" }} }} }},
                        shader {{ width = 20, height = 48, source = "{}", params = {{ tint = {{ {tint} }} }} }},
                        rect {{ width = 20, height = 20, background = "#0000FFFF", radius = 6, effect = {{ blur = 3 }} }} }} }} }}"##,
                frag.display()
            ))
        };
        let after = list("#FFFFFFFF", "#FFFF00FF", "0.5, 0, 0, 0.5");
        // Into the blurred box's 3-sigma reach, which starts at 59.
        let region = PhysicalRect { x0: 20, y0: 12, x1: 64, y1: 20 };
        assert_eq!(after.repaint_region(region), region);
        let before = list("#00FF00FF", "#000000FF", "0, 0, 0.5, 0.5");
        assert_partial_repaint_matches(&before, &after, &[region]);
        // Two apart, one of them through the blurred box's composite alone.
        assert_partial_repaint_matches(
            &before,
            &after,
            &[PhysicalRect { x0: 2, y0: 2, x1: 12, y1: 60 }, PhysicalRect { x0: 70, y0: 30, x1: 94, y1: 50 }],
        );
    }

    /// ADR-0258. A box changing within a frosted pill's reach, on the screen and inside a rounded
    /// card that seeds its offscreen from the screen, grows the repaint over the pill's whole read,
    /// so the pill blurs this frame's pixels only.
    #[test]
    fn a_partial_repaint_beside_a_frosted_pill_matches_a_whole_one() {
        // Solid grounds: a gradient's femtovg texture does not survive a glass's mid-frame flush
        // into the next paint, which is ADR-0256's to fix.
        let pair = |colour: &str| {
            format!(
                r##"row {{ spacing = 2, children = {{ rect {{ width = 10, height = 20, background = "{colour}" }},
                    rect {{ width = 40, height = 20, radius = 10, effect = {{ backdrop = {{ blur = 4 }} }} }},
                    rect {{ width = 10, height = 20, background = "#0000FFFF" }} }} }}"##
            )
        };
        let list = |colour: &str| {
            surface_96x64(&format!(
                r##"return panel {{ id = "bar", width = 96, height = 64, padding = 4, background = "#FF0000FF",
                    child = column {{ spacing = 4, children = {{ {},
                        rect {{ width = 88, height = 32, radius = 8, clip = "rounded", padding = 4,
                            background = "#FFFFFF40", children = {{ {} }} }} }} }} }}"##,
                pair(colour),
                pair(colour)
            ))
        };
        let (before, after) = (list("#00FF00FF"), list("#FFFF00FF"));
        // Both changed boxes, as a buffer-age union hands them over, before any backdrop growth.
        let damage = PhysicalRect { x0: 4, y0: 4, x1: 22, y1: 56 };
        let region = after.repaint_region(damage).intersect(PhysicalRect { x0: 0, y0: 0, x1: 96, y1: 64 });
        assert!(region.x1 > 60, "grown over the pills' reads: {region:?}");
        assert_partial_repaint_matches(&before, &after, &[region]);
    }

    /// ADR-0258. A region past the surface's edge still clears and redraws the part inside it.
    #[test]
    fn a_region_past_the_surfaces_edge_repaints_the_part_inside() {
        let list = |colour: &str| {
            surface_96x64(&format!(
                r##"return panel {{ id = "bar", width = 96, height = 64, background = "{colour}" }}"##
            ))
        };
        let region = PhysicalRect { x0: -8, y0: -8, x1: 40, y1: 30 };
        assert_partial_repaint_matches(&list("#00FF0080"), &list("#FF000080"), &[region]);
    }

    /// A transform moves the quad and its scissor together: a translated shader draws where it
    /// slid to, a scaled one past its layout box.
    #[test]
    fn a_transformed_shader_node_draws_where_it_is_painted() {
        let dir = tempfile::tempdir().unwrap();
        let frag = dir.path().join("blue.frag");
        std::fs::write(&frag, "void main() { fragColor = vec4(0.0, 0.0, 1.0, 1.0); }").unwrap();
        let src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 48, child = row {{ children = {{
                shader {{ width = 16, height = 16, source = "{0}", translate = {{ x = 16 }} }},
                shader {{ width = 16, height = 16, margin = {{ left = 8, top = 24 }}, source = "{0}", scale = 2 }} }} }} }}"##,
            frag.display()
        );
        let Some(px) = paint_with_gl(&src, (64, 48), &[(20, 8), (8, 8), (18, 18), (38, 38)]) else { return };
        assert_eq!(px, [(0, 0, 255, 255), (0, 0, 0, 0), (0, 0, 255, 255), (0, 0, 255, 255)]);

        let lua = Lua::new();
        let mut root = resolved_surface(
            &lua,
            &format!(
                r#"return panel {{ id = "bar", width = 64, height = 48, child = rect {{
                    width = 16, height = 16, children = {{ shader {{ width = 16, height = 16,
                        source = "{}", translate = {{ x = 8 }} }} }} }} }}"#,
                frag.display()
            ),
            LogicalSize { width: 64.0, height: 48.0 },
        );
        root.children[0].movement = Some(Box::new(MoveTween::test((16.0, 0.0))));
        let Some((instance, mut painter)) = test_painter(64, 48) else { return };
        let gl = test_gl(&instance);
        let mut stage = image_shader::ShaderStage::default();
        let whole = PhysicalRect { x0: 0, y0: 0, x1: 64, y1: 48 };
        execute(
            "test",
            &mut painter,
            &mut ImageCache::new(),
            &mut CaptureCache::default(),
            &build(&root, 1.0, None),
            1.0,
            (64.0, 48.0),
            &[whole],
            Some(Shaders { gl: &gl, stage: &mut stage }),
        );
        assert_eq!(pixel_at(painter.canvas_mut(), 28, 8), (0, 0, 255, 255));
        assert_eq!(pixel_at(painter.canvas_mut(), 12, 8), (0, 0, 0, 0));
    }

    /// ADR-0300. A flat `params` list fills a `float` or `vec4` array the shader indexes at run
    /// time; a short list leaves the rest zero.
    #[test]
    fn a_params_list_fills_a_uniform_array() {
        let dir = tempfile::tempdir().unwrap();
        let frag = dir.path().join("bars.frag");
        std::fs::write(
            &frag,
            "uniform float bars[4]; uniform vec4 tint[2];
            void main() { fragColor = vec4(bars[int(v_uv.x * 4.0)], tint[1].g, 0.0, 1.0); }",
        )
        .unwrap();
        let src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 16, child = shader {{ width = 64, height = 16,
                source = "{}", params = {{ bars = {{ 1, 0.2, 0.6 }}, tint = {{ 0, 0, 0, 0, 0, 1, 0, 0 }} }} }} }}"##,
            frag.display()
        );
        let Some(px) = paint_with_gl(&src, (64, 16), &[(8, 8), (24, 8), (40, 8), (56, 8)]) else { return };
        assert_eq!(px, [(255, 255, 0, 255), (51, 255, 0, 255), (153, 255, 0, 255), (0, 255, 0, 255)]);
    }

    /// A `width`x`height` PNG of straight RGBA `pixels`.
    fn png(dir: &std::path::Path, name: &str, (width, height): (u32, u32), pixels: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        ::image::RgbaImage::from_raw(width, height, pixels.to_vec()).unwrap().save(&path).unwrap();
        path
    }

    /// A `shader` samples its `images` entry at each texel centre, top row first, and reads the
    /// pixel size from `<name>_size`.
    #[test]
    fn a_shader_samples_its_image_and_reads_its_size() {
        let dir = tempfile::tempdir().unwrap();
        // Red and green over blue and white, opaque.
        let four = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let png = png(dir.path(), "four.png", (2, 2), &four);
        let frag = dir.path().join("tex.frag");
        std::fs::write(
            &frag,
            "void main() {
                vec2 centre = (floor(vec2(v_uv.x / 0.75, v_uv.y) * 2.0) + 0.5) / 2.0;
                fragColor = v_uv.x < 0.75 ? texture(tex, centre) : vec4(tex_size / 2.0, 0.0, 1.0);
            }",
        )
        .unwrap();
        let src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 16, child = shader {{ width = 64, height = 16,
                source = "{}", images = {{ tex = "{}" }} }} }}"##,
            frag.display(),
            png.display()
        );
        let Some(px) = paint_with_gl(&src, (64, 16), &[(8, 4), (36, 4), (8, 12), (36, 12), (56, 8)]) else { return };
        assert_eq!(
            px,
            [(255, 0, 0, 255), (0, 255, 0, 255), (0, 0, 255, 255), (255, 255, 255, 255), (255, 255, 0, 255)]
        );
        let wide = tests::png(dir.path(), "wide.png", (2060, 100), &vec![255; 2060 * 100 * 4]);
        let Some((_instance, mut painter)) = test_painter(16, 16) else { return };
        let mut cache = ImageCache::inline();
        let files = [(
            "tex".into(),
            wide.to_string_lossy().into_owned(),
            image::FileVersion::read(&wide),
            (NodeId::test(1), crate::layout::paint::ShaderRole::Node),
        )];
        let bound = sampler_images(painter.canvas_mut(), &mut cache, &files);
        let id = bound[0].1.expect("wide PNG uploads through sampler_images");
        assert_eq!(painter.canvas_mut().image_size(id).ok(), Some((2048, 99)));
        let wide_src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 16, child = shader {{ width = 64, height = 16,
                source = "{}", images = {{ tex = "{}" }} }} }}"##,
            frag.display(),
            wide.display()
        );
        let list =
            build(&resolved_surface(&Lua::new(), &wide_src, LogicalSize { width: 64.0, height: 16.0 }), 1.0, None);
        cache.set_texture_budget(0);
        cache.trim(|| {
            let mut pinned = Vec::new();
            list.image_requests(&mut pinned);
            pinned
        });
        assert!(!cache.take_freed() && cache.census().evicted == 0 && cache.census().ready == 1);
    }

    /// A file that is not there samples transparent black, one pixel in size, and the node still
    /// paints.
    #[test]
    fn a_shader_image_that_is_missing_samples_transparent_black() {
        let dir = tempfile::tempdir().unwrap();
        let frag = dir.path().join("tex.frag");
        std::fs::write(
            &frag,
            "void main() { fragColor = vec4(0.0, 1.0, 0.0, 1.0) * (1.0 - texture(tex, v_uv).a) * tex_size.x; }",
        )
        .unwrap();
        let src = format!(
            r##"return panel {{ id = "bar", width = 64, height = 16, child = shader {{ width = 64, height = 16,
                source = "{}", images = {{ tex = "{}/gone.png" }} }} }}"##,
            frag.display(),
            dir.path().display()
        );
        let Some(px) = paint_with_gl(&src, (64, 16), &[(8, 8), (56, 8)]) else { return };
        assert_eq!(px, [(0, 255, 0, 255); 2]);
    }

    #[test]
    fn a_rotated_child_under_a_blur_in_an_unclipped_root_paints() {
        let src = r##"return panel { id = "bar", width = 200, height = 100, clip = "none",
            child = rect { width = 80, height = 40, effect = { blur = 4 },
                children = { rect { width = 20, height = 20, background = "#ffffff", rotate = 5 } } } }"##;
        let Some(px) = paint_with_gl(src, (200, 100), &[(10, 10)]) else { return };
        assert!(px[0].3 > 0, "the rotated square paints under the blur: {px:?}");
    }
}
