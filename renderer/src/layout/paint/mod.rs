//! Draws a resolved layout tree onto a shared femtovg canvas.
//!
//! [`build_with_control()`] turns a resolved tree into plain Rust [`DisplayList`] data; [`execute`] sends it to
//! femtovg. `paint_surface` skips drawing and `eglSwapBuffers` when the list is unchanged, while
//! `build` stays testable without EGL. A full-surface commit recomposites the whole screen behind
//! it, so unchanged lists skip that cost. On an idle bar with a clock, a 1920x1200 wallpaper went
//! from repainting twice a second to never and niri CPU fell about a third.
//!
//! The canvas half, [`execute`] and everything it draws with, is in `canvas`.

mod build;
mod canvas;

#[cfg(test)]
pub(crate) use build::build;
pub use build::{FieldFocus, build_with_control};
#[cfg(test)]
pub(crate) use canvas::tests::{init_headless_egl, test_gl, text_painter};
pub use canvas::{DrawnImage, Shaders, execute, flush};

pub(crate) fn compose_preedit(
    text: &str,
    selection: (usize, usize),
    preedit: &str,
    cursor: (i32, i32),
) -> (String, std::ops::Range<usize>, Option<(usize, usize)>) {
    let (from, to) = (selection.0.min(selection.1), selection.0.max(selection.1));
    let mut content = String::with_capacity(text.len() - (to - from) + preedit.len());
    content.push_str(&text[..from]);
    content.push_str(preedit);
    content.push_str(&text[to..]);
    let at = |offset: i32| from + preedit.floor_char_boundary((offset as usize).min(preedit.len()));
    let caret = (cursor.0 >= 0 && cursor.1 >= 0).then(|| (at(cursor.0), at(cursor.1)));
    (content, from..from + preedit.len(), caret)
}

use crate::image::{self, Fit, Load};
use crate::layout::node::{self, BorderPaint, CaretStyle, EdgeInsets, Fill, Radii, Rgba, StyleRun, TextAlign};
use crate::layout::scene::NodeId;
use crate::text::snap::{COORD_LIMIT, LogicalRect, PhysicalRect, snap_to_physical};

/// Typed draw data. A kind with no [`PaintStyle`](node::PaintStyle) contributes no [`DrawCmd`]. No Lua values are
/// kept: mlua table identity would make a signal-resolved table unequal every pass.
#[derive(Debug, Clone, PartialEq)]
pub enum Draw {
    /// Box fill, then border, for containers and all surface roles.
    Box { background: Vec<Fill>, radius: Radii, border: BorderPaint, widths: EdgeInsets, dash: node::StrokeDash },
    Text {
        content: std::sync::Arc<str>,
        /// Byte ranges drawn in another face, underlined, or recoloured (ADR-0104).
        runs: Vec<StyleRun>,
        face: node::Typeface,
        color: Rgba,
        align: TextAlign,
        /// Center a `textfield` line; ordinary text starts at the top of its content box.
        centered: bool,
        /// A focused plain `textfield`'s `(anchor, caret, upstream)` as [`FieldFocus::Plain`] holds them (ADR-0236).
        /// Here rather than in a second command because the rects are glyph positions, and paint
        /// is where the glyphs are. `None` for every other node.
        caret: Option<(usize, usize, bool)>,
        /// The blink's phase; see [`FieldFocus::Plain`].
        caret_on: bool,
        /// The caret bar, drawn only with `caret`.
        caret_style: CaretStyle,
        /// A `multiline` field's wrap width and how far its rows scroll up, logical px.
        wrap: Option<(f32, f32)>,
        /// The build's scale, which the logical metrics are drawn at: like a `Path`'s, it makes a
        /// kept layer at another scale with the same buffer size compare unequal (#165).
        scale: f32,
    },
    /// Theme name, resolved in [`execute`]. Icons carry alpha separately because `Paint::image`
    /// takes it as an argument.
    Icon {
        name: String,
        px: u32,
        alpha: f32,
        /// `currentColor` tint (ADR-0072); `ImageCache` keys on it.
        color: Option<Rgba>,
    },
    /// Node box in physical pixels, used as the `ImageCache` key; the cache downscales a raster to
    /// cover it (ADR-0122).
    /// `retained` is the source this node last had a texture for, carried when `retain` is set
    /// and `source` has not caught up to it yet (ADR-0180); `canvas::run` draws it if `source` has no
    /// texture. Present only while the two differ, so a settled node's list stops changing.
    Image {
        /// Which retained node this is, so [`execute`] can report back the source it actually drew
        /// (ADR-0183). Readiness is not knowable anywhere else: only the draw has the exact cache
        /// key, and only it can tell a decode that landed from one that failed or was never asked.
        node: NodeId,
        source: String,
        fit: Fit,
        box_px: (u32, u32),
        alpha: f32,
        load: Load,
        retained: Option<String>,
        /// Mid-cross-dissolve (ADR-0181), the alpha `source` is drawn at over `retained`. `None`
        /// when the node is showing one picture, which is when `retained` is a gap cover rather
        /// than the source being crossed away from.
        dissolve: Option<f32>,
        /// The config shader this cross is drawn with, its `params` and `images` (ADR-0184).
        /// `None` is the built-in dissolve, and so is a shader that would not build.
        shader: Option<(std::path::PathBuf, Vec<node::ShaderParam>, Vec<SamplerFile>)>,
        /// `image.source_blur` in physical pixels (ADR-0240). `0` for no blur, which `ImageCache`
        /// never distinguishes from a request it decided not to run.
        blur_px: u32,
        radius: node::Radii,
        /// The node binds `status`, which reports the source's size.
        wants_size: bool,
        /// `image.playing`.
        playing: bool,
    },
    /// An output or window's contents (ADR-0248). `wayland::capture` owns the texture, keyed by `node`;
    /// this carries what a draw places it with and what the capture registry paces a source by,
    /// the same split `Draw::Image` makes between pixels and policy.
    Capture {
        node: NodeId,
        target: node::CaptureTarget,
        fit: Fit,
        alpha: f32,
        live: Option<f32>,
        paint_cursor: bool,
        region: Option<LogicalRect>,
    },
    /// A `shader` node (ADR-0253). `progress` in the list is what makes a tween repaint and damage it,
    /// and `version` is what makes an edited file reach the stage that recompiles it.
    Shader {
        source: std::path::PathBuf,
        version: crate::image::FileVersion,
        progress: f32,
        params: Vec<node::ShaderParam>,
        images: Vec<SamplerFile>,
        alpha: f32,
        /// The build's scale, which `u_size` is measured at, as a `Text`'s metrics are (#165).
        scale: f32,
    },
    /// A `path` node's commands, filled then stroked in node-local coordinates. They stay logical,
    /// and the scale `execute` multiplies them by is part of the draw, so a kept layer drawn at
    /// another scale with the same buffer size compares unequal.
    Path(node::VectorPath, f32),
    /// A subtree masked by the declaring node's rounded arc and, if it has one, its `mask` with
    /// the physical box an image mask is cached under (ADR-0255). Rectangular clips flatten into
    /// each command; rounded clips and masks stay grouped for [`execute`].
    Clipped { radius: Radii, mask: Option<(node::Mask, (u32, u32))>, commands: Vec<DrawCmd> },
    /// The subtree of a node with a `scale`/`rotate`/`translate` (ADR-0149), drawn under its
    /// affine. Coordinates inside are the untransformed absolute ones.
    Transformed { matrix: node::Affine, commands: Vec<DrawCmd> },
    /// Commands before `split` supply alpha, the rest supply content. One nested list keeps
    /// texture, capture and cache lifetime walks shared with every other painted group.
    NodeMask { invert: bool, radius: Radii, split: usize, commands: Vec<DrawCmd> },
    /// A box's shadow as one gradient quad under its fill (ADR-0254), cut out under the box when
    /// `knockout` (ADR-0260). `shadow.color` carries the inherited opacity.
    Shadow { shadow: node::Shadow, radius: Radii, knockout: bool },
    /// An `inset` shadow inside the padding box `widths` in from the box, drawn after the fill and
    /// before the children (ADR-0331). `shadow.color` carries the inherited opacity.
    InsetShadow { shadow: node::Shadow, radius: Radii, widths: EdgeInsets },
    /// A subtree drawn offscreen, then through its `shader`, then composited over its own shadow
    /// and through `effect.blur`, by `effect.blend` (ADR-0254, ADR-0336). `rect` is the node's box;
    /// `clip` covers everything the effect reaches, and is what a blend reads under it. A
    /// `silhouette` is a scoop's fill, and only its shadow draws, cut out under the box (ADR-0260).
    /// `alpha` fades the result: a shader layer's opacity, 1 for any other.
    Layer {
        effect: Box<node::Effect>,
        shader: Option<LayerShader>,
        silhouette: bool,
        alpha: f32,
        commands: Vec<DrawCmd>,
    },
    /// What the target already holds under the node's box, blurred by `sigma`, recoloured by `tone`
    /// and drawn through its `radius` at `alpha` (ADR-0256), then the `shader` reading it drawn over
    /// it. `clip` covers the 3 sigma the blur reads and the shader's padding. A `mask` scales the
    /// glass's coverage, with the physical box an image mask is cached under. `desktop` names the
    /// node whose capture of the desktop behind the surface goes under what the target holds.
    Backdrop {
        sigma: f32,
        tone: node::Tone,
        radius: Radii,
        alpha: f32,
        shader: Option<LayerShader>,
        mask: Option<(node::Mask, (u32, u32))>,
        desktop: Option<NodeId>,
    },
}

/// Set once any list holds an `input = "desktop"` backdrop, so shells without one never walk
/// their lists for them.
pub(crate) static DESKTOP_READS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `draw` reads what its target holds under it: a backdrop, or a layer blending onto it.
fn reads_under(draw: &Draw) -> bool {
    match draw {
        Draw::Backdrop { .. } => true,
        Draw::Layer { effect, .. } => effect.blend != node::Blend::Normal,
        _ => false,
    }
}

/// A shader's `images` entry: sampler name, path and the file's version, so an edit changes the list.
pub type SamplerFile = (String, String, crate::image::FileVersion);

/// A layer's `effect.shader` (ADR-0336). `version` is the file's, so an edit changes the list and
/// the stage recompiles (ADR-0253); `radius` is the node's outline, which `mantle_sdf` measures.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerShader {
    pub source: std::path::PathBuf,
    pub version: crate::image::FileVersion,
    pub params: Vec<node::ShaderParam>,
    pub images: Vec<SamplerFile>,
    pub progress: f32,
    pub radius: Radii,
    /// The build's scale, which its logical size and radii are measured at, as a `Draw::Shader`'s.
    pub scale: f32,
}

/// One drawable node: what, where, and its precomputed ancestor clip. Intersections are axis
/// aligned and associative, so [`execute`] can set one scissor instead of rebuilding a nest.
/// Geometry is in buffer pixels except a `Text`'s font metrics, which shaping reads logical.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawCmd {
    pub rect: LogicalRect,
    pub clip: PhysicalRect,
    pub draw: Draw,
}

impl DrawCmd {
    /// Upright text rasters are clipped when composited. Other layers bake in the clip.
    pub(crate) fn same_layer(&self, other: &Self) -> bool {
        self.rect == other.rect
            && (self.clip == other.clip || matches!(self.draw, Draw::Text { .. }))
            && self.draw == other.draw
    }
}

/// One `capture` node as `DisplayList::capture_nodes` reports it: identity plus everything
/// `wayland::App::sync_captures` paces a source by. No `fit`/`alpha`/`box_px`: those are draw
/// concerns the registry never reads.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureNode {
    pub node: NodeId,
    pub target: node::CaptureTarget,
    pub live: Option<f32>,
    pub paint_cursor: bool,
    pub region: Option<LogicalRect>,
}

/// One surface's draw order, flattened for equality so a re-resolve repaints only the surfaces
/// whose list changed (ADR-0044 decision 2). Float equality is safe because
/// identical inputs produce identical bits; `NaN` repaints forever rather than leaving stale
/// pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    pub commands: Vec<DrawCmd>,
}

impl Draw {
    /// The subtree a `Clipped`, `Transformed` or `Layer` group draws, which every walk over a list
    /// has to enter.
    pub(super) fn nested(&self) -> Option<&[DrawCmd]> {
        match self {
            Draw::Clipped { commands, .. }
            | Draw::Transformed { commands, .. }
            | Draw::Layer { commands, .. }
            | Draw::NodeMask { commands, .. } => Some(commands),
            _ => None,
        }
    }
}

/// Walks `commands` for a draw `matches`, a group before its subtree.
/// Shared by [`DisplayList::draws_any_of`] and [`DisplayList::captures_any_of`], which differ only
/// in which `Draw` variant and field they compare.
fn any_draw_matches(commands: &[DrawCmd], matches: impl Fn(&Draw) -> bool + Copy) -> bool {
    commands.iter().any(|command| {
        matches(&command.draw) || command.draw.nested().is_some_and(|nested| any_draw_matches(nested, matches))
    })
}

/// Whether `draw`'s pixels can change under an unchanged command: a decode or capture landing, a
/// animation frame (ADR-0258).
fn volatile(draw: &Draw) -> bool {
    matches!(
        draw,
        Draw::Image { .. } | Draw::Icon { .. } | Draw::Capture { .. } | Draw::Backdrop { desktop: Some(_), .. }
    ) || mask_file(draw).is_some()
}

/// The files a shader on `draw` samples, which load through the image cache like an `image`'s.
fn sampler_images(draw: &Draw) -> &[SamplerFile] {
    match draw {
        Draw::Shader { images, .. } | Draw::Image { shader: Some((_, _, images)), .. } => images,
        Draw::Layer { shader: Some(shader), .. } | Draw::Backdrop { shader: Some(shader), .. } => &shader.images,
        _ => &[],
    }
}

/// The file an image `mask` reads, which changes under an unchanged list as an `image`'s does.
fn mask_file(draw: &Draw) -> Option<&str> {
    match draw {
        Draw::Clipped { mask: Some((node::Mask { source: node::MaskSource::Image(file), .. }, _)), .. }
        | Draw::Backdrop { mask: Some((node::Mask { source: node::MaskSource::Image(file), .. }, _)), .. } => {
            Some(file)
        }
        _ => None,
    }
}

impl DisplayList {
    /// Whether any image, icon, file mask or shader sampler in this list draws one of `files` (ADR-0122). A background decode
    /// landing changes no list, since a list names the file and not the texture, so this is how
    /// `wayland::App` tells which surfaces' skipped repaint is now stale.
    pub fn draws_any_of(&self, files: &[std::path::PathBuf]) -> bool {
        if files.is_empty() {
            return false;
        }
        any_draw_matches(&self.commands, |draw| {
            matches!(draw, Draw::Image { source, retained, .. } if files.iter().any(|file| {
                file.as_os_str() == source.as_str()
                    || retained.as_ref().is_some_and(|cover| file.as_os_str() == cover.as_str())
            })) || matches!(draw, Draw::Icon { name, px, .. } if image::icons::resolve(name, *px)
                .is_some_and(|path| files.contains(&path)))
                || mask_file(draw).is_some_and(|mask| files.iter().any(|file| file.as_os_str() == mask))
                || sampler_images(draw)
                    .iter()
                    .any(|(_, path, _)| files.iter().any(|file| file.as_os_str() == path.as_str()))
        })
    }

    /// Whether this list draws an `icon`, whose file a theme switch changes under an unchanged list.
    pub fn draws_an_icon(&self) -> bool {
        any_draw_matches(&self.commands, |draw| matches!(draw, Draw::Icon { .. }))
    }

    /// Whether any `capture` in this list is one of `nodes` (ADR-0248): a landed frame names the
    /// node it uploads for, mirroring [`Self::draws_any_of`]'s file-name lookup for `image`.
    pub fn captures_any_of(&self, nodes: &[NodeId]) -> bool {
        any_draw_matches(
            &self.commands,
            |draw| matches!(draw, Draw::Capture { node, .. } | Draw::Backdrop { desktop: Some(node), .. } if nodes.contains(node)),
        )
    }

    /// Every `capture` node in this list, for `wayland::App::sync_captures` (ADR-0248):
    /// which sources to keep requesting, which to stop, and by what pacing and output.
    pub fn capture_nodes(&self, out: &mut Vec<CaptureNode>) {
        fn walk(commands: &[DrawCmd], out: &mut Vec<CaptureNode>) {
            for command in commands {
                match &command.draw {
                    Draw::Capture { node, target, live, paint_cursor, region, .. } => {
                        out.push(CaptureNode {
                            node: *node,
                            target: target.clone(),
                            live: *live,
                            paint_cursor: *paint_cursor,
                            region: *region,
                        });
                    }
                    draw => draw.nested().into_iter().for_each(|nested| walk(nested, out)),
                }
            }
        }
        walk(&self.commands, out)
    }

    /// Every `input = "desktop"` backdrop in this list and the area it reads, in buffer pixels:
    /// what `wayland::capture` captures behind the surface and reads back from it. The area is the
    /// bounds under the enclosing matrices cut to `surface`, as `read_target` copies it and
    /// stretches the capture over; a rotated one reads its bounding box, so the lens samples
    /// slightly off. A read with nothing on the surface is left out.
    ///
    /// ponytail: inside an offscreen (`Clipped`, `NodeMask`, `Layer`) the canvas matrix differs
    /// from the composed one, so the read can sit off. Upgrade path: walk those as `read_target`.
    pub fn desktop_reads(&self, surface: PhysicalRect, out: &mut Vec<(NodeId, PhysicalRect)>) {
        // No walk at all in a process no `input = "desktop"` was ever built in.
        if !DESKTOP_READS.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        fn walk(
            commands: &[DrawCmd],
            matrix: node::Affine,
            surface: PhysicalRect,
            out: &mut Vec<(NodeId, PhysicalRect)>,
        ) {
            for command in commands {
                match &command.draw {
                    Draw::Backdrop { desktop: Some(node), .. } => {
                        let read = transformed(matrix, command.clip).intersect(surface);
                        if !read.is_empty() {
                            out.push((*node, read));
                        }
                    }
                    Draw::Transformed { matrix: inner, commands } => {
                        walk(commands, node::compose_affine(matrix, *inner), surface, out)
                    }
                    draw => draw.nested().into_iter().for_each(|nested| walk(nested, matrix, surface, out)),
                }
            }
        }
        walk(&self.commands, node::IDENTITY_AFFINE, surface, out)
    }

    /// Requests whose textures the next paint would select, including an async stand-in if the
    /// exact physical size is still pending. `ImageCache::trim` resolves current file versions.
    pub(crate) fn image_requests<'a>(&'a self, out: &mut Vec<image::ImageRequest<'a>>) {
        fn walk<'a>(commands: &'a [DrawCmd], out: &mut Vec<image::ImageRequest<'a>>) {
            for command in commands {
                out.extend(sampler_images(&command.draw).iter().map(|(_, path, _)| {
                    image::ImageRequest::mask(
                        std::path::Path::new(path),
                        (image::MAX_SAMPLER_EDGE, image::MAX_SAMPLER_EDGE),
                    )
                }));
                match &command.draw {
                    Draw::Image { node, source, box_px, fit, blur_px, retained, playing, .. } => {
                        for path in std::iter::once(source).chain(retained.iter()) {
                            out.push(image::ImageRequest {
                                path: std::path::Path::new(path),
                                box_px: *box_px,
                                tint: None,
                                fit: *fit,
                                blur_px: *blur_px,
                                wants_size: false,
                                clock: Some((*node, *playing)),
                            });
                        }
                    }
                    draw => {
                        if let Draw::Clipped { mask, .. } | Draw::Backdrop { mask, .. } = draw
                            && let (Some(file), Some((_, box_px))) = (mask_file(draw), mask)
                        {
                            out.push(image::ImageRequest::mask(std::path::Path::new(file), *box_px));
                        }
                        draw.nested().into_iter().for_each(|nested| walk(nested, out));
                    }
                }
            }
        }
        walk(&self.commands, out);
    }

    /// The pixels that can differ from `previous`, empty if none can. Commands outside the common
    /// prefix and suffix are the only ones whose list entry differs, so their bounds, old and new,
    /// cover those. A texture changes under an unchanged entry (a decode or capture landing, an animation
    /// frame) only on a paint its surface owes for that (ADR-0182, ADR-0233), and then `textures`
    /// adds the bounds of every command drawing one. A rounded clip whose own fields match
    /// composites pixel for pixel, so both look inside it (ADR-0258). One rect per changed
    /// command, and one for a run whose length changed.
    pub fn damage_since(&self, previous: &DisplayList, textures: bool) -> Vec<PhysicalRect> {
        fn merged(rects: impl Iterator<Item = PhysicalRect>) -> Option<PhysicalRect> {
            rects.filter(|rect| !rect.is_empty()).reduce(PhysicalRect::union)
        }
        fn changed(old: &[DrawCmd], new: &[DrawCmd], out: &mut Vec<PhysicalRect>) {
            let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
            let (old, new) = (&old[prefix..], &new[prefix..]);
            let suffix = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
            let (old, new) = (&old[..old.len() - suffix], &new[..new.len() - suffix]);
            if old.len() != new.len() {
                out.extend(merged(old.iter().chain(new).map(command_bounds)));
                return;
            }
            for (a, b) in old.iter().zip(new).filter(|(a, b)| a != b) {
                match (&a.draw, &b.draw) {
                    (
                        Draw::Clipped { radius, mask, commands },
                        Draw::Clipped { radius: r, mask: m, commands: other },
                    ) if (a.rect, a.clip, radius, mask) == (b.rect, b.clip, r, m) => changed(commands, other, out),
                    _ => out.extend(merged([a, b].into_iter().map(command_bounds))),
                }
            }
        }
        fn textured(commands: &[DrawCmd], out: &mut Vec<PhysicalRect>) {
            for command in commands {
                match &command.draw {
                    Draw::Clipped { commands, .. } if mask_file(&command.draw).is_none() => textured(commands, out),
                    _ if any_draw_matches(std::slice::from_ref(command), volatile) => out.push(command_bounds(command)),
                    _ => {}
                }
            }
        }
        let mut damage = Vec::new();
        changed(&previous.commands, &self.commands, &mut damage);
        if textures {
            textured(&self.commands, &mut damage);
        }
        damage.retain(|r| !r.is_empty());
        self.expand_backdrops(&mut damage);
        damage
    }

    /// `damage` grown over every transformed group it touches (ADR-0258): their scissors follow
    /// their matrix, so they draw whole. Rounded clips and masks draw in part, so the walk goes
    /// into them.
    pub fn repaint_region(&self, damage: PhysicalRect) -> PhysicalRect {
        fn grow(commands: &[DrawCmd], region: PhysicalRect) -> PhysicalRect {
            commands.iter().fold(region, |region, command| match &command.draw {
                Draw::Clipped { commands, .. } => grow(commands, region),
                Draw::Transformed { .. } | Draw::NodeMask { .. } => {
                    let bounds = command_bounds(command);
                    if bounds.intersect(region).is_empty() { region } else { region.union(bounds) }
                }
                _ => region,
            })
        }
        // Grown until stable: a transform may reach a backdrop and a read area a transform.
        let mut grown = vec![grow(&self.commands, damage)];
        self.expand_backdrops(&mut grown);
        let grown = grown.into_iter().reduce(PhysicalRect::union).unwrap_or(damage);
        if grown == damage { damage } else { self.repaint_region(grown) }
    }

    /// Adds every backdrop's and blended layer's read area that `damage` reaches, until none is
    /// left, so a repainted backdrop reads only pixels drawn this frame (ADR-0256).
    pub fn expand_backdrops(&self, damage: &mut Vec<PhysicalRect>) {
        fn reads(commands: &[DrawCmd], matrices: &mut Vec<node::Affine>, out: &mut Vec<PhysicalRect>) {
            for command in commands {
                if reads_under(&command.draw) {
                    out.push(matrices.iter().rev().fold(command_bounds(command), |read, m| transformed(*m, read)))
                }
                match &command.draw {
                    Draw::Transformed { matrix, commands } => {
                        matrices.push(*matrix);
                        reads(commands, matrices, out);
                        matrices.pop();
                    }
                    draw => draw.nested().into_iter().for_each(|nested| reads(nested, matrices, out)),
                }
            }
        }
        let mut pending = Vec::new();
        reads(&self.commands, &mut Vec::new(), &mut pending);
        while let Some(at) = pending.iter().position(|read| {
            !damage.iter().any(|rect| rect.intersect(*read) == *read)
                && damage.iter().any(|rect| !rect.intersect(*read).is_empty())
        }) {
            damage.push(pending.swap_remove(at));
        }
    }
}

/// The most rects one paint repaints apart (ADR-0258); past it the cheapest pairs merge.
const MAX_REGIONS: usize = 4;

/// `rects` merged wherever a pair's union covers under 1.5x their summed area, which takes every
/// overlap, then pairwise, cheapest first, down to [`MAX_REGIONS`] (ADR-0258).
pub fn coalesce(mut rects: Vec<PhysicalRect>) -> Vec<PhysicalRect> {
    rects.retain(|rect| !rect.is_empty());
    // A relayout damages every command; the pairing below is quadratic per merge.
    if rects.len() > 32 {
        return rects.into_iter().reduce(PhysicalRect::union).into_iter().collect();
    }
    let area = |r: PhysicalRect| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0);
    loop {
        let pairs = (0..rects.len()).flat_map(|i| (i + 1..rects.len()).map(move |j| (i, j)));
        let cost =
            |&(i, j): &(usize, usize)| area(rects[i].union(rects[j])) as f64 / (area(rects[i]) + area(rects[j])) as f64;
        match pairs.map(|pair| (cost(&pair), pair)).min_by(|a, b| a.0.total_cmp(&b.0)) {
            Some((cost, (i, j))) if cost < 1.5 || rects.len() > MAX_REGIONS => {
                rects[i] = rects[i].union(rects[j]);
                rects.swap_remove(j);
            }
            _ => return rects,
        }
    }
}

/// Every pixel `command` can touch. `build_node` cuts each node's clip to its own box and
/// `execute` scissors every draw to it, so a leaf's clip bounds it, padded because femtovg
/// antialiases its scissor edge. A transformed group covers its commands' bounds under its matrix,
/// which femtovg composes with an outer one as the recursion does, and also those bounds
/// untransformed: the shader stage scissors by the raw clip under the innermost matrix alone.
fn command_bounds(command: &DrawCmd) -> PhysicalRect {
    const PAD: i32 = 2;
    let Draw::Transformed { matrix, commands } = &command.draw else {
        let clip = command.clip;
        return PhysicalRect {
            x0: clip.x0.saturating_sub(PAD),
            y0: clip.y0.saturating_sub(PAD),
            x1: clip.x1.saturating_add(PAD),
            y1: clip.y1.saturating_add(PAD),
        };
    };
    let Some(inner) = commands.iter().map(command_bounds).reduce(PhysicalRect::union) else {
        return PhysicalRect { x0: 0, y0: 0, x1: 0, y1: 0 };
    };
    inner.union(transformed(*matrix, inner))
}

/// `rect`'s bounds under `matrix`.
pub(crate) fn transformed(matrix: node::Affine, rect: PhysicalRect) -> PhysicalRect {
    if !matrix.iter().all(|n| n.is_finite()) {
        return UNCLIPPED;
    }
    let (x, y) = (rect.x0 as f32, rect.y0 as f32);
    let rect = LogicalRect { x, y, width: rect.x1 as f32 - x, height: rect.y1 as f32 - y };
    snap_to_physical(node::transformed_bounds(matrix, rect), 1.0)
}

fn grow_y(rect: LogicalRect, by: f32) -> LogicalRect {
    LogicalRect { y: rect.y - by, height: rect.height + 2.0 * by, ..rect }
}

fn grow(rect: LogicalRect, by: f32) -> LogicalRect {
    LogicalRect { x: rect.x - by, y: rect.y - by, width: rect.width + 2.0 * by, height: rect.height + 2.0 * by }
}

/// Where `area`, painted around a node's box `rect`, lands as that node's shadow: offset, and
/// scaled about the box's centre until the box has grown by `spread` a side. For a box that is
/// CSS's spread; for other content it is Qt's `shadowScale` (ADR-0254).
pub(crate) fn shadow_rect(rect: LogicalRect, area: LogicalRect, shadow: node::Shadow) -> LogicalRect {
    let axis = |start: f32, size: f32, from: f32, span: f32, offset: f32| {
        let k = if size > 0.0 { ((size + 2.0 * shadow.spread) / size).max(0.0) } else { 1.0 };
        let centre = start + size / 2.0;
        (centre + (from - centre) * k + offset, span * k)
    };
    let (x, width) = axis(rect.x, rect.width, area.x, area.width, shadow.offset.0);
    let (y, height) = axis(rect.y, rect.height, area.y, area.height, shadow.offset.1);
    LogicalRect { x, y, width, height }
}

/// The area `shadow` can reach around `rect`: its `shadow_rect` grown by 3 sigma.
pub(crate) fn shadow_reach(rect: LogicalRect, shadow: node::Shadow) -> LogicalRect {
    grow(shadow_rect(rect, rect, shadow), 1.5 * shadow.blur)
}

const LIMIT: i32 = COORD_LIMIT as i32;
/// Identity clip before any scissor is pushed: everywhere a snapped edge can be. A root's
/// `clip = "none"` and a non-finite matrix hand it to commands that take `x1 - x0` and `y1 - y0`
/// as a scissor or offscreen size, so both extents must fit an `i32` when subtracted.
pub(crate) const UNCLIPPED: PhysicalRect = PhysicalRect { x0: -LIMIT, y0: -LIMIT, x1: LIMIT, y1: LIMIT };

#[cfg(test)]
mod tests {
    use super::*;

    use mlua::Lua;

    use crate::layout::instance::SurfaceInstance;
    use crate::layout::scene::{LogicalSize, ResolvedNode, Scene};
    use crate::lua::nodes::{deserialize_lua_table, register_node_constructors};
    use crate::lua::signal;
    use crate::text::shaping::ShapingHandle;

    #[test]
    fn a_non_finite_matrix_bounds_a_rect_whose_width_fits_an_i32() {
        let rect = PhysicalRect { x0: 0, y0: 0, x1: 10, y1: 10 };
        let bounds = transformed([f32::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0], rect);
        assert!(bounds.x1.checked_sub(bounds.x0).is_some() && bounds.y1.checked_sub(bounds.y0).is_some(), "{bounds:?}");
        assert!(bounds.x0 < 0 && bounds.x1 > 10, "still covers anywhere it could draw: {bounds:?}");
    }

    #[test]
    fn preedit_replaces_the_selection_and_floors_utf8_cursor_offsets() {
        let (shown, range, caret) = compose_preedit("aéb", (1, 3), "語文", (4, 5));
        assert_eq!(shown, "a語文b");
        assert_eq!(range, 1..7);
        assert_eq!(caret, Some((4, 4)));
        assert_eq!(compose_preedit("aéb", (1, 3), "語", (-1, -1)).2, None);
    }

    /// Evaluates `lua_src` as one surface's tree, applies it, and returns the resolved root at
    /// `size`. Panics on any layout error: every fixture below is a config this harness controls,
    /// so a rejection is this test's own bug, not something to assert on.
    pub(super) fn resolved_surface(lua: &Lua, lua_src: &str, size: LogicalSize) -> ResolvedNode {
        register_node_constructors(lua).unwrap();
        signal::register(lua, signal::DirtyFlag::new()).unwrap();
        let table: mlua::Table = lua.load(lua_src).eval().unwrap();
        let surface = deserialize_lua_table(&table).unwrap();
        let shaping = ShapingHandle::spawn();
        let mut scene = Scene::new();
        let instances = [SurfaceInstance {
            instance_id: "bar@TEST".to_string(),
            declared_id: "bar".to_string(),
            output: "TEST".to_string(),
            available: size,
            measured_axes: (false, false),
        }];
        scene.apply(&[surface], &instances, &shaping, lua).unwrap();
        scene.surface("bar@TEST").unwrap().clone()
    }

    #[test]
    fn a_list_knows_which_files_it_draws_through_a_rounded_clip_too() {
        let lua = Lua::new();
        let src = r##"return panel { id = "bar", width = 200, height = 40,
            child = rect { width = 100, height = 40, radius = 8, clip = "rounded",
                children = { image { source = "/tmp/a.png", async = true, width = "fill", height = "fill" } } } }"##;
        let tree = resolved_surface(&lua, src, LogicalSize { width: 200.0, height: 40.0 });
        let list = build(&tree, 1.0, None);
        assert!(list.draws_any_of(&[std::path::PathBuf::from("/tmp/a.png")]));
        assert!(!list.draws_any_of(&[std::path::PathBuf::from("/tmp/b.png")]));
        assert!(!list.draws_an_icon(), "an image is not themed");
        // The same walk names the pin `ImageCache::trim` keeps: the path with the box the image
        // was keyed on, the 100x40 rect it fills.
        let pinned = pins(&list);
        assert_eq!(pinned, vec![(std::path::PathBuf::from("/tmp/a.png"), (100, 40))]);

        // A shader's sampler is drawn from a file too, so its rewrite has to repaint (ADR-0371).
        let src = r##"return panel { id = "bar", width = 64, height = 16, child = shader { width = 64, height = 16,
            source = "/tmp/fx.frag", images = { tex = "/tmp/tex.png" } } }"##;
        let list = build(&resolved_surface(&lua, src, LogicalSize { width: 64.0, height: 16.0 }), 1.0, None);
        assert!(list.draws_any_of(&[std::path::PathBuf::from("/tmp/tex.png")]));
    }

    #[test]
    fn changed_svg_files_invalidate_absolute_and_theme_icons_in_nested_groups() {
        let dir = tempfile::tempdir().unwrap();
        let svg = dir.path().join("letters.svg");
        std::fs::write(&svg, r#"<svg xmlns="http://www.w3.org/2000/svg"><text>Icon</text></svg>"#).unwrap();
        for name in [svg.to_str().unwrap(), "letters"] {
            let src = format!(
                r#"return panel {{ id='bar', width=64, height=64,
                child=rect {{ width=64, height=64, rotate=15, radius=8, clip='rounded',
                    children={{icon {{name={name:?}, size=64}}}} }} }}"#
            );
            let list =
                build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 64.0, height: 64.0 }), 1.0, None);
            let previous = image::icons::FIXTURE_ICONS.replace(Some(dir.path().to_path_buf()));
            let matches = list.draws_any_of(std::slice::from_ref(&svg));
            let unrelated = list.draws_any_of(&[dir.path().join("other.svg")]);
            let empty = list.draws_any_of(&[]);
            image::icons::FIXTURE_ICONS.replace(previous);
            assert!(matches, "{name}: an unchanged icon must repaint when its font-dependent SVG is evicted");
            assert!(!unrelated && !empty, "{name}: unrelated files must not repaint the icon");
            assert!(list.draws_an_icon(), "{name}: a theme switch reaches a nested icon");
        }
    }

    /// `child` in a 96x48 panel, built at scale 1.
    pub(super) fn masked(child: &str) -> DisplayList {
        let src = format!(r#"return panel {{ id = "bar", width = 96, height = 48, child = {child} }}"#);
        build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 96.0, height: 48.0 }), 1.0, None)
    }

    pub(super) const IMAGE_MASKED: &str = r##"rect { width = 80, height = 32, background = "#0000FFFF",
        border_width = 1, border_color = "#FFFFFFFF", mask = { source = "/tmp/m.png" },
        children = { rect { width = 30, height = "fill", background = "#FF0000FF" } } }"##;

    /// A mask texture changes under an unchanged list like an `image`'s: a decode landing, an animation
    /// frame, the file rewritten. So it is pinned, marks its surface stale, and damages its group.
    #[test]
    fn an_image_mask_is_a_texture_for_pinning_staleness_and_damage() {
        let list = masked(IMAGE_MASKED);
        let pinned = pins(&list);
        assert_eq!(pinned, [(std::path::PathBuf::from("/tmp/m.png"), (80, 32))]);
        assert!(list.draws_any_of(&[std::path::PathBuf::from("/tmp/m.png")]));
        assert!(!list.draws_any_of(&[std::path::PathBuf::from("/tmp/other.png")]));
        assert_eq!(list.damage_since(&list, true), [PhysicalRect { x0: -2, y0: -2, x1: 82, y1: 34 }]);
        assert!(list.damage_since(&list, false).is_empty(), "no texture moved: the surface owes no paint");
    }

    #[test]
    fn damage_is_the_changed_commands_old_and_new_bounds_and_nothing_when_unchanged() {
        let cmd = |x: f32| {
            let rect = LogicalRect { x, y: 10.0, width: 20.0, height: 20.0 };
            let draw = Draw::Box {
                background: vec![Fill::Color(Rgba { r: 1.0, g: 1.0, b: 1.0, a: 1.0 })],
                radius: Radii::default(),
                border: BorderPaint::default(),
                widths: EdgeInsets::default(),
                dash: node::StrokeDash::default(),
            };
            DrawCmd { rect, clip: snap_to_physical(rect, 1.0), draw }
        };
        let before = DisplayList { commands: vec![cmd(0.0), cmd(100.0), cmd(500.0)] };
        let after = DisplayList { commands: vec![cmd(0.0), cmd(140.0), cmd(500.0)] };
        assert_eq!(after.damage_since(&before, true), [PhysicalRect { x0: 98, y0: 8, x1: 162, y1: 32 }]);
        assert!(before.damage_since(&before, true).is_empty());
        let transformed = |matrix| DisplayList {
            commands: vec![DrawCmd { draw: Draw::Transformed { matrix, commands: vec![cmd(100.0)] }, ..cmd(100.0) }],
        };
        assert_eq!(
            transformed([2.0, 0.0, 0.0, 2.0, 0.0, 0.0])
                .damage_since(&transformed([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]), true),
            [PhysicalRect { x0: 98, y0: 8, x1: 244, y1: 64 }]
        );
        assert_eq!(
            transformed([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
                .damage_since(&transformed([1.0, 0.0, 0.0, 1.0, 20.0, 0.0]), true),
            [PhysicalRect { x0: 98, y0: 8, x1: 142, y1: 32 }],
            "a move repaints both painted positions"
        );
    }

    /// Each image `ImageCache::trim` would pin for `list`, as its path and box.
    pub(super) fn pins(list: &DisplayList) -> Vec<(std::path::PathBuf, (u32, u32))> {
        let mut requests = Vec::new();
        list.image_requests(&mut requests);
        requests.into_iter().map(|request| (request.path.to_path_buf(), request.box_px)).collect()
    }

    pub(super) fn effect_surface(child: &str) -> DisplayList {
        let src =
            format!(r##"return panel {{ id = "bar", width = 200, height = 100, padding = 40, child = {child} }}"##);
        build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 200.0, height: 100.0 }), 1.0, None)
    }

    /// As [`effect_surface`], from a whole config.
    pub(super) fn effect_surface_src(src: &str) -> DisplayList {
        build(&resolved_surface(&Lua::new(), src, LogicalSize { width: 200.0, height: 100.0 }), 1.0, None)
    }

    /// A translate is logical, so at scale 2 its drawn bounds move twice as far as its offset.
    #[test]
    fn a_translated_nodes_bounds_follow_it_at_buffer_scale() {
        let src = r##"return panel { id = "bar", width = 200, height = 100, padding = 40,
            child = rect { width = 20, height = 20, background = "#ffffff", translate = { x = 10 } } }"##;
        let list = build(&resolved_surface(&Lua::new(), src, LogicalSize { width: 200.0, height: 100.0 }), 2.0, None);
        let moved = list.commands.iter().find(|cmd| matches!(cmd.draw, Draw::Transformed { .. })).unwrap();
        let bounds = command_bounds(moved);
        assert!(bounds.x0 <= 80 && bounds.x1 >= 140, "box 80..120 drawn at 100..140: {bounds:?}");
    }

    /// ADR-0256. A frosted node shows what is under it, so a change its blur reaches repaints it,
    /// and one out of its reach does not.
    #[test]
    fn a_change_within_a_backdrops_reach_damages_the_frosted_node() {
        let surface = |spacing: i32, colour: &str| {
            effect_surface(&format!(
                r##"row {{ spacing = {spacing}, children = {{ rect {{ width = 10, height = 20, background = "{colour}" }},
                    rect {{ width = 40, height = 20, effect = {{ backdrop = {{ blur = 4 }} }} }} }} }}"##
            ))
        };
        for (spacing, reached) in [(4, true), (30, false)] {
            let damage = surface(spacing, "#ff0000").damage_since(&surface(spacing, "#00ff00"), true);
            let frosted = 50 + spacing + 40;
            assert_eq!(damage.iter().any(|r| r.x1 >= frosted), reached, "spacing {spacing}: {damage:?}");
        }
    }

    fn glass(x0: i32, x1: i32) -> DrawCmd {
        let clip = PhysicalRect { x0, y0: 0, x1, y1: 10 };
        let rect = LogicalRect { x: x0 as f32, y: 0.0, width: (x1 - x0) as f32, height: 10.0 };
        DrawCmd {
            rect,
            clip,
            draw: Draw::Backdrop {
                sigma: 1.0,
                tone: node::Tone::default(),
                radius: Radii::default(),
                alpha: 1.0,
                shader: None,
                mask: None,
                desktop: None,
            },
        }
    }

    /// A desktop backdrop is read, and repaints when its capture lands; at opacity 0 it draws
    /// nothing and so is never read, which keeps a hidden node from capturing the screen.
    #[test]
    fn a_desktop_backdrop_is_read_only_while_it_draws() {
        let glass = |opacity: f32| {
            effect_surface(&format!(
                r#"rect {{ width = 40, height = 20, opacity = {opacity},
                    effect = {{ shader = {{ source = "/s.frag", input = "desktop" }} }} }}"#
            ))
        };
        let (list, mut reads) = (glass(1.0), Vec::new());
        list.desktop_reads(UNCLIPPED, &mut reads);
        let [(node, _)] = reads[..] else { panic!("one read: {reads:?}") };
        assert!(list.captures_any_of(&[node]), "a landed desktop repaints its surface");
        assert!(list.commands.iter().any(|cmd| volatile(&cmd.draw)), "under an unchanged list");
        reads.clear();
        glass(0.0).desktop_reads(UNCLIPPED, &mut reads);
        assert!(reads.is_empty(), "{reads:?}");
        // A shader layer's subtree draws whole only while the layer does (#117).
        let hidden = effect_surface(
            r#"rect { width = 40, height = 20, opacity = 0, effect = { shader = { source = "/s.frag" } },
                children = { rect { width = 40, height = 20, effect = { shader = { source = "/s.frag", input = "desktop" } } } } }"#,
        );
        hidden.desktop_reads(UNCLIPPED, &mut reads);
        assert!(reads.is_empty(), "under a hidden shader: {reads:?}");
    }

    /// A desktop read lies under its own and its ancestors' translate and scale, cut to the
    /// surface as `read_target` copies it. The panel is 200x100 and the 40x20 box sits at (40, 40).
    #[test]
    fn a_desktop_read_follows_the_enclosing_translate_and_scale() {
        let surface = PhysicalRect { x0: 0, y0: 0, x1: 200, y1: 100 };
        let read = |style: &str| {
            let list = effect_surface(&format!(
                r#"rect {{ width = 40, height = 20, {style},
                    effect = {{ shader = {{ source = "/s.frag", input = "desktop" }} }} }}"#
            ));
            let mut reads = Vec::new();
            list.desktop_reads(surface, &mut reads);
            reads.pop().map(|(_, rect)| rect)
        };
        let rect = |x0, y0, x1, y1| Some(PhysicalRect { x0, y0, x1, y1 });
        assert_eq!(read("translate = { x = 100, y = 30 }"), rect(140, 70, 180, 90));
        // Scale 2 about the centre (60, 50): 40 wide x 20 tall becomes 80 x 40.
        assert_eq!(read("scale = 2"), rect(20, 30, 100, 70));
        assert_eq!(read("scale = 2, translate = { x = 5, y = 3 }"), rect(25, 33, 105, 73));
        assert_eq!(read("translate = { x = 130, y = 50 }"), rect(170, 90, 200, 100), "cut to the surface");
        assert_eq!(read("translate = { x = 300 }"), None, "none of it on the surface");
    }

    /// ADR-0256. A later glass repainting reaches an earlier one whose read it covers, and a read
    /// already inside the damage adds nothing.
    #[test]
    fn backdrop_damage_expands_to_a_fixpoint_and_skips_covered_reads() {
        let list = DisplayList { commands: vec![glass(0, 40), glass(30, 100), glass(92, 94)] };
        let mut damage = vec![PhysicalRect { x0: 90, y0: 0, x1: 95, y1: 10 }];
        list.expand_backdrops(&mut damage);
        let pad = |x0, x1| PhysicalRect { x0: x0 - 2, y0: -2, x1: x1 + 2, y1: 12 };
        assert_eq!(damage[1..], [pad(30, 100), pad(0, 40)]);
    }

    /// A blended layer reads under its whole clip, so damage touching it repaints all of it.
    #[test]
    fn a_blended_layer_damages_its_whole_read() {
        let effect = node::Effect { blend: node::Blend::Multiply, ..node::Effect::default() };
        let draw =
            Draw::Layer { effect: Box::new(effect), shader: None, silhouette: false, alpha: 1.0, commands: Vec::new() };
        let mut damage = vec![PhysicalRect { x0: 30, y0: 0, x1: 31, y1: 1 }];
        DisplayList { commands: vec![DrawCmd { draw, ..glass(0, 40) }] }.expand_backdrops(&mut damage);
        assert_eq!(damage[1..], [PhysicalRect { x0: -2, y0: -2, x1: 42, y1: 12 }]);
    }

    /// ADR-0256. A glass nested in groups damages its own read area mapped through the enclosing
    /// matrices, not the whole group.
    #[test]
    fn a_nested_glass_damages_its_own_read_area_through_its_matrices() {
        let group = |draw| DrawCmd { draw, ..glass(0, 200) };
        let scaled = Draw::Transformed { matrix: [2.0, 0.0, 0.0, 2.0, 0.0, 0.0], commands: vec![glass(10, 20)] };
        let clipped =
            Draw::Clipped { radius: Radii::from(4.0), mask: None, commands: vec![group(scaled), glass(150, 160)] };
        let list = DisplayList { commands: vec![group(clipped)] };
        let mut damage = vec![PhysicalRect { x0: 30, y0: 0, x1: 31, y1: 1 }];
        list.expand_backdrops(&mut damage);
        assert_eq!(damage[1..], [PhysicalRect { x0: 16, y0: -4, x1: 44, y1: 24 }]);
    }

    /// ADR-0258. Rects merge where their union costs under 1.5x their summed area, overlapping
    /// ones always, and the cheapest pairs merge until at most four are left.
    #[test]
    fn repaint_rects_merge_when_cheap_and_down_to_four() {
        let rect = |x0, y0, side| PhysicalRect { x0, y0, x1: x0 + side, y1: y0 + side };
        let (shader, clock) = (rect(10, 10, 100), rect(1300, 10, 20));
        assert_eq!(coalesce(vec![shader, clock]), [shader, clock], "far apart stay apart");
        assert_eq!(coalesce(vec![shader, rect(50, 50, 100)]), [rect(10, 10, 140)], "overlapping merge");
        assert_eq!(coalesce(vec![rect(0, 0, 10), rect(10, 0, 10)]), [PhysicalRect { x0: 0, y0: 0, x1: 20, y1: 10 }]);
        let five: Vec<_> = (0..5).map(|i| rect(i * 300, 0, 10)).collect();
        let merged = coalesce(five);
        assert_eq!(merged.len(), 4, "{merged:?}");
    }

    /// ADR-0258. Each changed command damages its own bounds, so a shader at one end and a clock at
    /// the other are two rects, not the panel between them.
    #[test]
    fn two_far_changes_damage_two_rects() {
        let list = |colour: &str| {
            effect_surface(&format!(
                r##"row {{ spacing = 60, children = {{ rect {{ width = 10, height = 10, background = "{colour}" }},
                    rect {{ width = 10, height = 10, background = "#ffffff" }},
                    rect {{ width = 10, height = 10, background = "{colour}" }} }} }}"##
            ))
        };
        let damage = list("#ff0000").damage_since(&list("#00ff00"), true);
        assert_eq!(damage.len(), 2, "{damage:?}");
    }

    /// ADR-0258. A rounded clip composites pixel for pixel, so a change or a texture inside one
    /// damages that child alone rather than the whole group.
    #[test]
    fn a_change_inside_a_rounded_clip_damages_that_child_alone() {
        let list = |color: &str| {
            effect_surface(&format!(
                r##"rect {{ width = 120, height = 40, radius = 8, clip = "rounded", children = {{ row {{ children = {{
                    rect {{ width = 20, height = 20, background = "{color}" }},
                    rect {{ width = 20, height = 20, background = "#ffffff" }},
                    image {{ source = "/tmp/i.png", width = 20, height = 20 }} }} }} }} }}"##
            ))
        };
        let damage = list("#ff0000").damage_since(&list("#00ff00"), true);
        assert_eq!(
            damage,
            [PhysicalRect { x0: 38, y0: 38, x1: 62, y1: 62 }, PhysicalRect { x0: 78, y0: 38, x1: 102, y1: 62 }]
        );
    }

    /// ADR-0258. A repaint touching a transformed group grows to take it whole, inside a rounded
    /// clip too, and on through whatever that growth then touches. A layer draws its offscreen
    /// whole anyway, so it only clips the repaint, as a plain box does.
    #[test]
    fn a_repaint_takes_every_transformed_group_it_touches_whole() {
        let list = effect_surface(
            r##"row { spacing = 4, clip = "none", children = {
                rect { width = 20, height = 20, background = "#ffffff", effect = { blur = 1 } },
                rect { width = 30, height = 20, radius = 4, clip = "rounded", children = {
                    rect { width = 20, height = 20, background = "#ffffff", scale = 2 } } },
                rect { width = 20, height = 20, background = "#ffffff", scale = 2 } } }"##,
        );
        let clipped = list.commands.iter().find(|c| matches!(c.draw, Draw::Clipped { .. })).unwrap();
        let Draw::Clipped { commands, .. } = &clipped.draw else { unreachable!() };
        let inner = command_bounds(&commands[0]);
        let outer = command_bounds(list.commands.last().unwrap());
        assert!(!inner.intersect(outer).is_empty(), "the two scaled boxes overlap: {inner:?} {outer:?}");
        let blurred = PhysicalRect { x0: 44, y0: 44, x1: 48, y1: 48 };
        assert_eq!(list.repaint_region(blurred), blurred);
        // Past the clipped one in list order, so only a second pass reaches it.
        let touching = PhysicalRect { x0: 125, y0: 44, x1: 127, y1: 48 };
        assert_eq!(list.repaint_region(touching), inner.union(outer));
    }

    /// A shadow moving repaints where it was and where it lands, not only the node's box.
    #[test]
    fn a_moved_shadow_damages_both_its_old_and_new_extent() {
        let at = |y: i32| {
            effect_surface(&format!(
                r##"rect {{ width = 40, height = 20, background = "#ffffff", shadows = {{ {{ offset = {{ y = {y} }} }} }} }}"##
            ))
        };
        let damage = at(30).damage_since(&at(10), true);
        assert!(
            damage.iter().any(|r| r.y0 <= 50 && r.y1 >= 90 && r.x0 <= 40 && r.x1 >= 80),
            "the old shadow at 50..70 and the new one at 70..90: {damage:?}"
        );
    }
}
