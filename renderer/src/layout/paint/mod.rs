//! Draws a resolved layout tree onto a shared femtovg canvas.
//!
//! [`build_with_control()`] turns a resolved tree into plain Rust [`DisplayList`] data; [`execute`] sends it to
//! femtovg. `paint_surface` skips drawing and `eglSwapBuffers` when the list is unchanged, while
//! `build` stays testable without EGL. A full-surface commit recomposites the whole screen behind
//! it, so unchanged lists skip that cost (ADR-0063).
//!
//! The canvas half, [`execute`] and everything it draws with, is in `canvas`.

mod build;
mod canvas;
pub mod shader;

#[cfg(test)]
pub(crate) use build::build;
pub use build::{FieldFocus, build_with_control};
#[cfg(test)]
pub(crate) use canvas::tests::{init_headless_egl, test_gl, test_painter, text_painter};
pub use canvas::{DrawnImage, RepaintSplit, Shaders, execute, flush};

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

use crate::geometry::{COORD_LIMIT, LogicalRect, PhysicalRect, snap_to_physical};
use crate::image::{self, Fit, Load};
use crate::layout::node::{self, BorderPaint, CaretStyle, EdgeInsets, Fill, Radii, Rgba, StyleRun, TextAlign};
use crate::layout::scene::NodeId;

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
        /// The opacity every colour here already carries, for the glyphs that ignore colour (#216).
        opacity: f32,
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
    /// Theme names, resolved in [`execute`]. Icons carry alpha separately because `Paint::image`
    /// takes it as an argument.
    Icon {
        names: std::sync::Arc<[String]>,
        px: u32,
        /// The output's, which picks a theme's directories.
        output_scale: f32,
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

/// A shader's `images` entry: sampler name, path, the file's version, so an edit changes the list,
/// and the shader it belongs to, whose sampler holds its last texture while a new file decodes
/// (ADR-0430).
pub type SamplerFile = (String, String, crate::image::FileVersion, SamplerOwner);

/// A node and which of its shaders, so a `shader` node and its `effect.shader` never hold each
/// other's texture under one sampler name.
pub type SamplerOwner = (NodeId, ShaderRole);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderRole {
    Node,
    Effect,
    Backdrop,
    Transition,
}

/// A layer's `effect.shader` (ADR-0336). `version` is the file's, so an edit changes the list and
/// the stage recompiles (ADR-0253); `radius` is the node's outline, which `mantle_sdf` measures.
/// `area` is all the program may draw, in buffer pixels: its padding and what the node paints past it.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerShader {
    pub source: std::path::PathBuf,
    pub version: crate::image::FileVersion,
    pub params: Vec<node::ShaderParam>,
    pub images: Vec<SamplerFile>,
    pub progress: f32,
    pub radius: Radii,
    pub area: PhysicalRect,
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
    /// The subtree a `Clipped`, `Transformed`, `Layer` or `NodeMask` group draws, which every walk
    /// over a list has to enter.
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
fn any_draw_matches(commands: &[DrawCmd], matches: impl Fn(&Draw) -> bool + Copy) -> bool {
    commands.iter().any(|command| {
        matches(&command.draw) || command.draw.nested().is_some_and(|nested| any_draw_matches(nested, matches))
    })
}

/// Visits every command with the matrix enclosing it, a group before its subtree.
fn walk<'a>(commands: &'a [DrawCmd], matrix: node::Affine, visit: &mut dyn FnMut(&'a DrawCmd, node::Affine)) {
    for command in commands {
        visit(command, matrix);
        let inner = match &command.draw {
            Draw::Transformed { matrix: inner, .. } => node::compose_affine(matrix, *inner),
            _ => matrix,
        };
        if let Some(nested) = command.draw.nested() {
            walk(nested, inner, visit);
        }
    }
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
            })) || matches!(draw, Draw::Icon { names, px, output_scale, .. } if image::icons::resolve(names, *px, *output_scale)
                .is_some_and(|path| files.contains(&path))
                // A listed path just deleted no longer resolves, and its fallback is due.
                || names.iter().any(|name| files.iter().any(|file| file.as_os_str() == name.as_str())))
                || mask_file(draw).is_some_and(|mask| files.iter().any(|file| file.as_os_str() == mask))
                || sampler_images(draw)
                    .iter()
                    .any(|(_, path, ..)| files.iter().any(|file| file == std::path::Path::new(path.as_str())))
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

    /// Whether a `capture` or desktop read in this list goes on landing frames.
    pub(crate) fn draws_a_live_capture(&self) -> bool {
        any_draw_matches(&self.commands, |draw| {
            matches!(draw, Draw::Capture { live: Some(_), .. } | Draw::Backdrop { desktop: Some(_), .. })
        })
    }

    /// Every `capture` node in this list, for `wayland::App::sync_captures` (ADR-0248):
    /// which sources to keep requesting, which to stop, and by what pacing and output.
    pub fn capture_nodes(&self, out: &mut Vec<CaptureNode>) {
        walk(&self.commands, node::IDENTITY_AFFINE, &mut |command, _| {
            if let Draw::Capture { node, target, live, paint_cursor, region, .. } = &command.draw {
                let (target, live, paint_cursor, region) = (target.clone(), *live, *paint_cursor, *region);
                out.push(CaptureNode { node: *node, target, live, paint_cursor, region });
            }
        })
    }

    /// Every `capture` in this list with its box, `fit` and enclosing matrix: the size its picture is read at.
    pub fn capture_boxes(&self) -> Vec<(NodeId, LogicalRect, Fit, node::Affine)> {
        let mut out = Vec::new();
        walk(&self.commands, node::IDENTITY_AFFINE, &mut |command, matrix| {
            if let Draw::Capture { node, fit, .. } = &command.draw {
                out.push((*node, command.rect, *fit, matrix));
            }
        });
        out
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
        walk(&self.commands, node::IDENTITY_AFFINE, &mut |command, matrix| {
            if let Draw::Backdrop { desktop: Some(node), .. } = &command.draw {
                let read = transformed(matrix, command.clip).intersect(surface);
                if !read.is_empty() {
                    out.push((*node, read));
                }
            }
        })
    }

    /// Requests whose textures the next paint would select, including an async stand-in if the
    /// exact physical size is still pending. `ImageCache::trim` resolves current file versions.
    pub(crate) fn image_requests<'a>(&'a self, out: &mut Vec<image::ImageRequest<'a>>) {
        walk(&self.commands, node::IDENTITY_AFFINE, &mut |command, _| {
            let draw = &command.draw;
            for (_, path, ..) in sampler_images(draw) {
                out.push(image::ImageRequest::sampler(std::path::Path::new(path)));
            }
            if let Draw::Image { node, source, box_px, fit, blur_px, retained, playing, .. } = draw {
                for path in std::iter::once(source).chain(retained.iter()) {
                    out.push(image::ImageRequest {
                        path: std::path::Path::new(path),
                        box_px: *box_px,
                        tint: None,
                        fit: *fit,
                        blur_px: *blur_px,
                        wants_size: false,
                        clock: Some((*node, *playing)),
                        fit_inside: false,
                    });
                }
            }
            if let Draw::Clipped { mask, .. } | Draw::Backdrop { mask, .. } = draw
                && let (Some(file), Some((_, box_px))) = (mask_file(draw), mask)
            {
                out.push(image::ImageRequest::mask(std::path::Path::new(file), *box_px));
            }
        });
    }

    /// The pixels that can differ from `previous`, empty if none can. Commands outside the common
    /// prefix and suffix are the only ones whose list entry differs, so their bounds, old and new,
    /// cover those. A texture changes under an unchanged entry (a decode or capture landing, an animation
    /// frame) only on a paint its surface owes for that (ADR-0182, ADR-0233), and then `textures`
    /// adds the bounds of every command drawing one. A rounded clip whose own fields match
    /// composites pixel for pixel, so both look inside it (ADR-0258). One rect per changed
    /// command, and one for a run whose length changed.
    /// `landed` adds the shader draws sampling one of those files, the decodes that landed since the
    /// surface last painted (ADR-0430), apart from `textures` so a GIF frame elsewhere does not rerun
    /// every shader.
    pub fn damage_since(
        &self,
        previous: &DisplayList,
        textures: bool,
        landed: &[std::path::PathBuf],
    ) -> Vec<PhysicalRect> {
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
        fn textured(commands: &[DrawCmd], out: &mut Vec<PhysicalRect>, draws: impl Fn(&Draw) -> bool + Copy) {
            for command in commands {
                match &command.draw {
                    Draw::Clipped { commands, .. } if mask_file(&command.draw).is_none() => {
                        textured(commands, out, draws)
                    }
                    _ if any_draw_matches(std::slice::from_ref(command), draws) => out.push(command_bounds(command)),
                    _ => {}
                }
            }
        }
        let mut damage = Vec::new();
        changed(&previous.commands, &self.commands, &mut damage);
        if textures {
            textured(&self.commands, &mut damage, volatile);
        }
        if !landed.is_empty() {
            let samples = |draw: &Draw| {
                sampler_images(draw)
                    .iter()
                    .any(|(_, path, ..)| landed.iter().any(|file| file == std::path::Path::new(path.as_str())))
            };
            textured(&self.commands, &mut damage, samples);
        }
        damage.retain(|r| !r.is_empty());
        self.expand_backdrops(&mut damage);
        damage
    }

    /// `damage` grown over every transformed or node-masked group it touches (ADR-0258): the first's
    /// scissors follow its matrix, the second's offscreens draw whole. A rounded clip and its own
    /// mask draw in part, so the walk goes into them.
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

    /// What to repaint of `surface` for `damage`, in at most [`MAX_REGIONS`] rects. A merge can cut a
    /// group or a read neither rect touched, so the merged rects grow again until none merges.
    pub fn repaint_regions(&self, mut rects: Vec<PhysicalRect>, surface: PhysicalRect) -> Vec<PhysicalRect> {
        loop {
            let count = rects.len();
            rects = coalesce(rects.into_iter().map(|rect| self.repaint_region(rect).intersect(surface)).collect());
            if rects.len() == count {
                return rects;
            }
        }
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
/// CSS's spread; for other content it is Qt's `shadowScale` (ADR-0254). Nothing scales a point, so a
/// zero-size box grows by a positive `spread` itself. One closed on a single axis casts nothing: a
/// drawer at height 0 would keep a line of shadow.
pub(crate) fn shadow_rect(rect: LogicalRect, area: LogicalRect, shadow: node::Shadow) -> LogicalRect {
    if shadow.spread > 0.0 && [rect.width, rect.height, area.width, area.height].iter().all(|size| *size <= 0.0) {
        let point = LogicalRect { x: rect.x + shadow.offset.0, y: rect.y + shadow.offset.1, width: 0.0, height: 0.0 };
        return grow(point, shadow.spread);
    }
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

    /// Evaluates `lua_src` as one surface's tree, applies it, and returns the resolved root at
    /// `size`. Panics on any layout error: every fixture below is a config this harness controls,
    /// so a rejection is this test's own bug, not something to assert on.
    pub(super) fn resolved_surface(lua: &Lua, lua_src: &str, size: LogicalSize) -> ResolvedNode {
        resolved_surface_in(lua, lua_src, size, &ShapingHandle::spawn())
    }

    /// [`resolved_surface`], measuring text through `shaping`.
    pub(super) fn resolved_surface_in(
        lua: &Lua,
        lua_src: &str,
        size: LogicalSize,
        shaping: &ShapingHandle,
    ) -> ResolvedNode {
        register_node_constructors(lua).unwrap();
        signal::register(lua, signal::DirtyFlag::new()).unwrap();
        let table: mlua::Table = lua.load(lua_src).eval().unwrap();
        let surface = deserialize_lua_table(&table).unwrap();
        let mut scene = Scene::new();
        let instances = [SurfaceInstance {
            instance_id: "bar@TEST".to_string(),
            declared_id: "bar".to_string(),
            output: "TEST".to_string(),
            available: size,
            measured_axes: (false, false),
        }];
        scene.apply(&[surface], &instances, shaping, lua).unwrap();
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

        let src = r##"return panel { id = "bar", width = 16, height = 16,
            child = icon { name = { "/no/such/mantle-a.png", "/no/such/mantle-b.png" } } }"##;
        let list = build(&resolved_surface(&lua, src, LogicalSize { width: 16.0, height: 16.0 }), 1.0, None);
        assert!(list.draws_any_of(&["/no/such/mantle-b.png".into()]), "a deleted file's icon owes its fallback");
        assert!(!list.draws_any_of(&["/no/such/mantle-c.png".into()]));

        // A shader's sampler is drawn from a file too, so its rewrite has to repaint (ADR-0371).
        let src = r##"return panel { id = "bar", width = 64, height = 16, child = shader { width = 64, height = 16,
            source = "/tmp/fx.frag", images = { tex = "/tmp/tex.png" } } }"##;
        let list = build(&resolved_surface(&lua, src, LogicalSize { width: 64.0, height: 16.0 }), 1.0, None);
        assert!(list.draws_any_of(&[std::path::PathBuf::from("/tmp/tex.png")]));
        let mut requests = Vec::new();
        list.image_requests(&mut requests);
        assert_eq!(requests, [image::ImageRequest::sampler(std::path::Path::new("/tmp/tex.png"))]);
        // Its landing repaints it under an unchanged list, and only its landing (ADR-0430).
        let landed = |file: &str| list.damage_since(&list, true, &[std::path::PathBuf::from(file)]);
        assert_eq!(landed("/tmp/tex.png"), [PhysicalRect { x0: -2, y0: -2, x1: 66, y1: 18 }]);
        assert!(landed("/tmp/other.png").is_empty(), "nor an owed paint for another file");
        // The cache keys by `Path`, so another spelling of the file shares the decode that landed.
        assert_eq!(landed("/tmp//tex.png"), [PhysicalRect { x0: -2, y0: -2, x1: 66, y1: 18 }]);
    }

    /// `child` in a 96x48 panel, built at scale 1.
    pub(super) fn masked(child: &str) -> DisplayList {
        let src = format!(r#"return panel {{ id = "bar", width = 96, height = 48, child = {child} }}"#);
        build(&resolved_surface(&Lua::new(), &src, LogicalSize { width: 96.0, height: 48.0 }), 1.0, None)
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
        assert_eq!(after.damage_since(&before, true, &[]), [PhysicalRect { x0: 98, y0: 8, x1: 162, y1: 32 }]);
        assert!(before.damage_since(&before, true, &[]).is_empty());
        let transformed = |matrix| DisplayList {
            commands: vec![DrawCmd { draw: Draw::Transformed { matrix, commands: vec![cmd(100.0)] }, ..cmd(100.0) }],
        };
        assert_eq!(
            transformed([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]).damage_since(
                &transformed([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
                true,
                &[]
            ),
            [PhysicalRect { x0: 98, y0: 8, x1: 244, y1: 64 }]
        );
        assert_eq!(
            transformed([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]).damage_since(
                &transformed([1.0, 0.0, 0.0, 1.0, 20.0, 0.0]),
                true,
                &[]
            ),
            [PhysicalRect { x0: 98, y0: 8, x1: 142, y1: 32 }],
            "a move repaints both painted positions"
        );
    }

    #[test]
    fn an_animated_image_and_a_live_capture_stop_at_zero_opacity() {
        for (opacity, runs) in [("1", true), ("0", false)] {
            let list = effect_surface(&format!(
                r#"rect {{ width = 40, height = 20, opacity = {opacity}, children = {{
                    capture {{ output = "TEST", live = true, width = 20, height = 20 }},
                    image {{ source = "/a.gif", width = 20, height = 20 }} }} }}"#
            ));
            assert_eq!(list.draws_a_live_capture(), runs, "opacity {opacity}");
            let playing = |draw: &Draw| matches!(draw, Draw::Image { playing: true, .. });
            assert_eq!(any_draw_matches(&list.commands, playing), runs, "opacity {opacity}");
            let mut captures = Vec::new();
            list.capture_nodes(&mut captures);
            assert_eq!((captures.len(), pins(&list).len()), (1, 1), "both keep their picture at opacity {opacity}");
        }
    }

    /// The first command whose draw `matches`, a group before its subtree.
    pub(super) fn find_draw<'a>(commands: &'a [DrawCmd], matches: &dyn Fn(&Draw) -> bool) -> Option<&'a DrawCmd> {
        commands.iter().find_map(|cmd| match matches(&cmd.draw) {
            true => Some(cmd),
            false => cmd.draw.nested().and_then(|nested| find_draw(nested, matches)),
        })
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
            let damage = surface(spacing, "#ff0000").damage_since(&surface(spacing, "#00ff00"), true, &[]);
            let frosted = 50 + spacing + 40;
            assert_eq!(damage.iter().any(|r| r.x1 >= frosted), reached, "spacing {spacing}: {damage:?}");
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
        assert!(list.draws_a_live_capture(), "at most once per frame callback, so never while covered");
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

    /// ADR-0258. Two changes either side of a glass merge into one region; it takes the glass's whole
    /// read, or the glass would blur its own last frame.
    #[test]
    fn merged_regions_take_a_glass_between_them_whole() {
        let list = effect_surface_src(
            r#"return panel { id = "bar", width = 200, height = 100, child = rect { width = 10, height = 50,
                margin = { left = 95, top = 25 }, effect = { backdrop = { blur = 1 } } } }"#,
        );
        let glass = find_draw(&list.commands, &|draw| matches!(draw, Draw::Backdrop { .. })).expect("a glass");
        let read = command_bounds(glass);
        let side = |x0, x1| PhysicalRect { x0, y0: 45, x1, y1: 55 };
        let (left, right) = (side(10, 85), side(115, 190));
        assert!(left.intersect(read).is_empty() && right.intersect(read).is_empty(), "neither touches it: {read:?}");
        let regions = list.repaint_regions(vec![left, right], PhysicalRect { x0: 0, y0: 0, x1: 200, y1: 100 });
        assert_eq!(regions, [PhysicalRect { x0: 10, y0: read.y0, x1: 190, y1: read.y1 }]);
    }

    /// A shadow moving repaints where it was and where it lands, not only the node's box.
    #[test]
    fn a_moved_shadow_damages_both_its_old_and_new_extent() {
        let at = |y: i32| {
            effect_surface(&format!(
                r##"rect {{ width = 40, height = 20, background = "#ffffff", shadows = {{ {{ offset = {{ y = {y} }} }} }} }}"##
            ))
        };
        let damage = at(30).damage_since(&at(10), true, &[]);
        assert!(
            damage.iter().any(|r| r.y0 <= 50 && r.y1 >= 90 && r.x0 <= 40 && r.x1 >= 80),
            "the old shadow at 50..70 and the new one at 70..90: {damage:?}"
        );
    }
}
