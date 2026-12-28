//! Runs a config-supplied fragment shader over an `image` node's two transition endpoints
//! (ADR-0184), over a `shader` node's box with no endpoints (ADR-0253), or over a node's painted
//! subtree as an `effect.shader` (ADR-0336, [`ShaderStage::content`]), which is what makes a
//! wipe, a disc or a pixelate a config's to write rather than a name this engine has to ship.
//!
//! # What the engine draws around the shader
//!
//! femtovg batches; a shader run has to happen *between* its draws, not beside them. So `draw`
//! flushes the canvas, draws one quad into the target already bound, which is how a dissolve inside
//! `draw_clipped`'s offscreen still composites through its parent's rounded mask, and resets the state
//! femtovg expects with `settle`. The other passes draw through the stage's own framebuffer and
//! restore the previous one.
//!
//! # Failure
//!
//! A shader that will not compile or link is reported once per revision and that path is refused
//! until the file changes, which drops the node back to `layout::paint`'s cross-dissolve until
//! then: a real fallback rather than a snap (ADR-0181). A `shader` node has no fallback and
//! draws nothing (ADR-0253); an `effect.shader` leaves its node as painted (ADR-0336).
//!
//! A shader that compiles and draws something ugly draws it: the engine cannot tell intent from
//! mistake. A shader that hangs the GPU hangs the session, and nothing here promises otherwise --
//! this is the config's own code, at the same trust level as the `process.run` it can already call,
//! with a worse failure mode and no containment claimed.

mod blend;
mod blur;
mod contract;
mod program;
mod shrink;
mod state;

pub use blend::{BlendPass, PRESENT};
pub use blur::BlurPass;
pub use shrink::Shrink;

use rustc_hash::FxHashMap as HashMap;
use std::path::{Path, PathBuf};

use femtovg::renderer::OpenGl;
use femtovg::rgb::FromSlice;
use femtovg::{Canvas, ImageFlags, ImageId, ImageSource};
use glow::HasContext;
use shared::error;

use crate::geometry::{LogicalRect, PhysicalRect};
use crate::layout::node;
use blur::Blur;
use contract::{FADE, VERTEX, Variant, assemble};
use state::{attach, bind_quad, quad_pass, settle, used_box};

/// A compiled config shader and the uniform locations it turned out to have.
struct Program {
    program: glow::Program,
    from: Option<glow::UniformLocation>,
    to: Option<glow::UniformLocation>,
    input: Option<glow::UniformLocation>,
    input_blurred: Option<glow::UniformLocation>,
    input_rect: Option<glow::UniformLocation>,
    input_box: Option<glow::UniformLocation>,
    progress: Option<glow::UniformLocation>,
    size: Option<glow::UniformLocation>,
    from_rect: Option<glow::UniformLocation>,
    to_rect: Option<glow::UniformLocation>,
    fill: Option<glow::UniformLocation>,
    tiled: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
    radii: Option<glow::UniformLocation>,
    reach: Option<glow::UniformLocation>,
    power: Option<glow::UniformLocation>,
    round: Option<glow::UniformLocation>,
    shape: Option<glow::UniformLocation>,
    shape_len: Option<glow::UniformLocation>,
    /// Every other active uniform, by the name a config's `params` key has to match. A shader may
    /// declare one and never use it, in which case the compiler drops it and it is absent here;
    /// supplying a value for it is not an error. Carries its components per element, its element
    /// count (1 unless an array), and whether a `params` entry of another count has been logged for
    /// this revision.
    params: HashMap<String, (glow::UniformLocation, usize, usize, std::cell::Cell<bool>)>,
    /// A `shader` node's `images`, in the order its prelude declares them: sampler and `_size`.
    images: Vec<(Option<glow::UniformLocation>, Option<glow::UniformLocation>)>,
}

/// An `images` entry's texture and its size in pixels.
type SamplerTexture = (glow::Texture, (usize, usize));

/// A transition's two endpoint textures, and where each sits inside the node's box after its
/// `fit`.
pub struct Cross {
    pub from: ImageId,
    pub to: ImageId,
    /// Fitted rects, absolute like `rect`; the prelude reads them as fractions of it.
    pub from_rect: LogicalRect,
    pub to_rect: LogicalRect,
    /// `fit = "tile"`: each rect is one tile of a texture that repeats, so nothing is outside it.
    pub tiled: bool,
}

/// What one run draws: the endpoints if it is a transition, and how far across the run is.
pub struct Run<'a> {
    /// `None` for a `shader` node (ADR-0253), compiled without [`contract::SAMPLERS`].
    pub cross: Option<Cross>,
    /// The node's box, absolute in the surface.
    pub rect: LogicalRect,
    /// Shader coordinates stay in the shell's logical units while the quad uses buffer pixels.
    pub logical_size: (f32, f32),
    /// The node's paint-only affine (ADR-0149), about its own origin, or `None` for no transform.
    /// Applied to the quad's corners here rather than by femtovg, which never sees this draw.
    pub transform: Option<node::Affine>,
    /// The scissor this draw is under, absolute in the surface, already intersected down the
    /// ancestor chain. femtovg scissors paths through a uniform its own shader reads, so a quad
    /// this stage draws is clipped by nothing unless this stage clips it.
    pub clip: PhysicalRect,
    /// The framebuffer being drawn into: its size, and where its top-left sits in surface
    /// coordinates. Both are needed inside `draw_clipped`'s offscreen, whose origin is the clip's
    /// corner rather than the screen's.
    pub target_size: (f32, f32),
    pub target_origin: (f32, f32),
    /// What the node inherited, applied by [`contract::EPILOGUE`] after the config's `main`.
    pub opacity: f32,
    /// Corner radii in logical px (top-left, top-right, bottom-right, bottom-left) and their smoothing, already fitted to the box.
    pub radii: node::Radii,
    /// The box `radii` round, in logical px from the node's corner: the visible picture.
    pub round: LogicalRect,
    pub progress: f32,
    pub params: &'a [node::ShaderParam],
    /// A `shader` node's `images` by sampler name, `None` for one with no texture, which samples
    /// transparent black. Sorted as the parser leaves them; they name the program.
    pub images: &'a [(&'a str, Option<ImageId>)],
}

/// One [`ShaderStage::content`] run: `input` through the program into `target`, which is the same
/// size.
pub struct ContentRun<'a> {
    pub input: ImageId,
    /// `u_input_blurred`, the same size as `input`; `input` itself when nothing filtered it.
    pub blurred: ImageId,
    pub target: ImageId,
    /// The used part of `input`, `blurred` and `target`; `u_input_box` assumes all three allocate alike.
    pub size: (usize, usize),
    /// The textures' `(x, y, w, h)` in box fractions, as `u_input_rect` and the span of `v_uv`.
    pub rect: [f32; 4],
    /// Where the program draws, as `(x, y, w, h)` fractions of `size`; the rest is cleared.
    pub drawn: [f32; 4],
    /// The node's box in logical px, rounded by `radii` for `mantle_sdf`.
    pub logical_size: (f32, f32),
    pub radii: node::Radii,
    pub progress: f32,
    pub params: &'a [node::ShaderParam],
    /// As [`Run::images`], on the units after `u_input` and `u_input_blurred`.
    pub images: &'a [(&'a str, Option<ImageId>)],
}

/// Compiled config shaders for this GL context, and the one quad they all draw.
#[derive(Default)]
pub struct ShaderStage {
    /// Per [`ProgramKey`] and file version; `None` is a version that failed and was reported, not retried until the bytes change.
    /// ponytail: a name set a node stopped using stays until teardown.
    programs: HashMap<ProgramKey, (crate::image::FileVersion, Option<Program>)>,
    /// [`contract::FADE`], compiled on first use. `None` until then; `Some(None)` if the engine's own shader
    /// would not build, which is not tried again -- the same shape `programs` uses, and the point
    /// where a node drops back to the two-draw approximation.
    fade: Option<Option<Program>>,
    /// Positions and texture coordinates for one quad, rewritten per draw because the corners carry
    /// the node's transform.
    quad: Option<(glow::VertexArray, glow::Buffer)>,
    vertex: Option<glow::Shader>,
    /// `blur::BLUR`, built on first use, in `fade`'s shape.
    blur: Option<Option<Blur>>,
    /// `blend::BLEND`, built on first use, in `fade`'s shape.
    blending: Option<Option<blend::Blending>>,
    /// `shrink::SHRINK`, built on first use, in `fade`'s shape.
    shrinking: Option<Option<shrink::Shrinking>>,
    /// What every pass but [`Self::draw`] draws through, created on first use.
    framebuffer: Option<glow::Framebuffer>,
    /// A 1x1 transparent image standing in for an `images` entry with none.
    blank: Option<ImageId>,
    /// The driver's compiler ran since the app last released it.
    pub compiled: bool,
}

impl ShaderStage {
    /// Draws `run` with the config shader at `effect`, or with the engine's own [`contract::FADE`] when
    /// `effect` is `None` *or* the config's would not build. Answers `false` for anything that
    /// stops it, which leaves the caller's two-draw approximation to take the frame.
    ///
    /// A config shader that fails falls back to `FADE` rather than to the caller: an effect that
    /// stops compiling is a reason to lose the effect, not a reason to lose correct compositing
    /// (ADR-0186).
    ///
    /// # Safety
    ///
    /// `gl` must be the context current on this thread, and `canvas` the femtovg canvas sharing
    /// it. Neither can be checked here, and every GL object this stage owns belongs to that one
    /// context.
    pub unsafe fn draw(
        &mut self,
        gl: &glow::Context,
        canvas: &mut Canvas<OpenGl>,
        effect: Option<&Path>,
        run: &Run,
    ) -> bool {
        let cross = match &run.cross {
            Some(cross) => match (canvas.get_native_texture(cross.from), canvas.get_native_texture(cross.to)) {
                (Ok(from), Ok(to)) => Some((from, to, cross)),
                _ => return false,
            },
            None => None,
        };
        // Before the program is borrowed, because this needs `self` mutably and that borrow would
        // still be live.
        // SAFETY: caller's contract.
        let Some(quad) = (unsafe { self.ensure_quad(gl) }) else { return false };
        let blank = self.blank_image(canvas, run.images);
        let variant = if run.cross.is_some() { Variant::Cross } else { Variant::Plain };
        let key = effect.map(|path| program_key(path, variant, run.images));
        // SAFETY: caller's contract.
        let chosen = key.as_ref().filter(|key| unsafe { self.ensure_program(gl, key, run.images) });
        let program = match chosen {
            Some(key) => self.programs.get(key).and_then(|(_, program)| program.as_ref()),
            // A `shader` node has nothing to fall back to.
            None if run.cross.is_none() => return false,
            None => {
                // SAFETY: caller's contract.
                unsafe { self.ensure_fade(gl) };
                self.fade.as_ref().and_then(Option::as_ref)
            }
        };
        let Some(program) = program else { return false };
        let Some(textures) = sampler_textures(canvas, run.images, blank) else { return false };
        let first = if run.cross.is_some() { 2 } else { 0 };

        // Everything femtovg has recorded so far has to reach the framebuffer before this quad
        // does; `gl.flush()` would not, because the queue this drains is femtovg's own, on the CPU.
        crate::layout::paint::flush(canvas);

        // SAFETY: caller's contract, and what the run changes is put back below before femtovg
        // records another command. That runs on the failing path too: a run that gives up
        // inside `render` has already changed state.
        unsafe {
            let drew = Self::render(gl, program, quad, cross, (first, &textures), run);
            settle(gl, first as usize + textures.len());
            drew
        }
    }

    /// Draws the chosen program's quad. Takes no `self`: the program arrives by reference, which
    /// is what lets the caller pick between a config's and the engine's own without cloning either
    /// or holding a borrow of the map across the draw.
    ///
    /// # Safety
    ///
    /// The context is current, and the caller puts its state back ([`settle`]).
    unsafe fn render(
        gl: &glow::Context,
        program: &Program,
        quad: (glow::VertexArray, glow::Buffer),
        cross: Option<(glow::Texture, glow::Texture, &Cross)>,
        (first, images): (u32, &[SamplerTexture]),
        run: &Run,
    ) -> bool {
        let (Some(width), Some(height)) = (positive(run.rect.width), positive(run.rect.height)) else {
            return false;
        };

        // SAFETY: caller's contract.
        unsafe {
            let vertices = quad_corners(run.rect, run.transform, run.target_size, run.target_origin);
            bind_quad(gl, program.program, quad, vertices.as_flattened().try_into().expect("4 corners of 4"));

            if let Some((from, to, cross)) = cross {
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(from));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(to));
                gl.uniform_1_i32(program.from.as_ref(), 0);
                gl.uniform_1_i32(program.to.as_ref(), 1);
                let relative = |inner: LogicalRect| {
                    [
                        (inner.x - run.rect.x) / width,
                        (inner.y - run.rect.y) / height,
                        inner.width / width,
                        inner.height / height,
                    ]
                };
                gl.uniform_4_f32_slice(program.from_rect.as_ref(), &relative(cross.from_rect));
                gl.uniform_4_f32_slice(program.to_rect.as_ref(), &relative(cross.to_rect));
                gl.uniform_4_f32(program.fill.as_ref(), 0.0, 0.0, 0.0, 0.0);
                gl.uniform_1_i32(program.tiled.as_ref(), i32::from(cross.tiled));
            }

            bind_samplers(gl, program, first, images);

            gl.uniform_1_f32(program.progress.as_ref(), run.progress);
            gl.uniform_1_f32(program.opacity.as_ref(), run.opacity);
            Self::set_shape(gl, program, &run.radii, run.round, run.logical_size);
            Self::set_params(gl, program, run.params);

            // Premultiplied source-over, and `FUNC_ADD` set rather than inherited: nothing in
            // femtovg ever sets an equation, so it is whatever GL was left at.
            gl.enable(glow::BLEND);
            gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
            gl.blend_func_separate(glow::ONE, glow::ONE_MINUS_SRC_ALPHA, glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::STENCIL_TEST);
            gl.disable(glow::CULL_FACE);

            // The ancestor clip, which femtovg applies to its own paths through a uniform this
            // quad never reads, moved with the quad. GL scissors from the bottom left, so the box
            // is flipped in the target it is being drawn into.
            let clip = run.transform.map_or(run.clip, |matrix| super::transformed(matrix, run.clip));
            let (target_width, target_height) = run.target_size;
            let (left, right) = (clip.x0 as f32 - run.target_origin.0, clip.x1 as f32 - run.target_origin.0);
            let (top, bottom) = (clip.y0 as f32 - run.target_origin.1, clip.y1 as f32 - run.target_origin.1);
            let x = left.max(0.0);
            let y = (target_height - bottom).max(0.0);
            let scissor_width = right.min(target_width) - x;
            let scissor_height = bottom.min(target_height) - top.max(0.0);
            if scissor_width <= 0.0 || scissor_height <= 0.0 {
                return false;
            }
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x as i32, y as i32, scissor_width as i32, scissor_height as i32);

            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
        true
    }

    /// [`ShaderStage::blank`], created the first time `images` is not empty; `None` before that or if it will not build.
    fn blank_image(&mut self, canvas: &mut Canvas<OpenGl>, images: &[(&str, Option<ImageId>)]) -> Option<ImageId> {
        if self.blank.is_none() && !images.is_empty() {
            let pixel = femtovg::imgref::Img::new([0u8; 4].as_rgba(), 1, 1);
            self.blank = canvas.create_image(ImageSource::from(pixel), ImageFlags::PREMULTIPLIED).ok();
        }
        self.blank
    }

    /// Binds the shape uniforms behind `mantle_sdf`: `radii` rounding `round`, in a node of `logical_size`.
    ///
    /// # Safety
    ///
    /// The context is current and `program` is in use.
    unsafe fn set_shape(
        gl: &glow::Context,
        program: &Program,
        radii: &node::Radii,
        round: LogicalRect,
        logical_size: (f32, f32),
    ) {
        let squircles = radii.squircles(round.width, round.height);
        let reach: [f32; 4] = std::array::from_fn(|i| squircles[i].map_or(radii.0[i], |s| s.reach));
        let power: [f32; 4] = std::array::from_fn(|i| squircles[i].map_or(2.0, |s| s.power));
        let reads_shape = program.shape.is_some() || program.shape_len.is_some();
        let polygon =
            radii.2.as_ref().filter(|_| reads_shape).map_or_else(Vec::new, |outline| outline.sdf_polygon(round));
        let points: Vec<f32> = polygon.iter().flat_map(|p| [p.x as f32, p.y as f32]).collect();
        // SAFETY: caller's contract.
        unsafe {
            if !points.is_empty() {
                gl.uniform_4_f32_slice(program.shape.as_ref(), &[&points[..], &[0.0; 2][..points.len() % 4]].concat());
            }
            gl.uniform_1_i32(program.shape_len.as_ref(), polygon.len() as i32);
            gl.uniform_4_f32_slice(program.radii.as_ref(), &radii.0);
            gl.uniform_4_f32_slice(program.reach.as_ref(), &reach);
            gl.uniform_4_f32_slice(program.power.as_ref(), &power);
            gl.uniform_4_f32(program.round.as_ref(), round.x, round.y, round.width, round.height);
            gl.uniform_2_f32(program.size.as_ref(), logical_size.0, logical_size.1);
        }
    }

    /// Binds every `params` uniform the program has.
    ///
    /// # Safety
    ///
    /// The context is current and `program` is in use.
    unsafe fn set_params(gl: &glow::Context, program: &Program, params: &[node::ShaderParam]) {
        // SAFETY: caller's contract.
        unsafe {
            // Every param the program has, not only the ones this node supplied. A uniform holds
            // its value in the program, and two nodes sharing one shader would otherwise inherit
            // each other's: the one that omits `softness` would get whatever the other last set.
            for (name, (location, width, length, warned)) in &program.params {
                let count = width * length;
                // Empty when this node leaves it out: a parsed list holds at least one number.
                let given = params.iter().find(|(param, _)| param == name).map_or(&[][..], |(_, value)| value);
                // Logged, not refused: the mismatch is only knowable here, after the pass.
                if !given.is_empty() && given.len() != count && !warned.replace(true) {
                    error!("`params.{name}` has {} numbers for a uniform of {count}; padded or truncated", given.len());
                }
                let padded: Vec<f32>;
                let value = if given.len() == count {
                    given
                } else {
                    padded = given.iter().copied().chain(std::iter::repeat(0.0)).take(count).collect();
                    &padded
                };
                match width {
                    2 => gl.uniform_2_f32_slice(Some(location), value),
                    3 => gl.uniform_3_f32_slice(Some(location), value),
                    4 => gl.uniform_4_f32_slice(Some(location), value),
                    _ => gl.uniform_1_f32_slice(Some(location), value),
                }
            }
        }
    }

    /// Runs the `effect.shader` at `source` over `run.input`, writing every pixel of `run.target`
    /// (ADR-0336). Answers `false`, drawing nothing, for a program that will not build, a texture
    /// that is gone or no framebuffer.
    ///
    /// # Safety
    ///
    /// As [`ShaderStage::draw`].
    pub unsafe fn content(
        &mut self,
        gl: &glow::Context,
        canvas: &mut Canvas<OpenGl>,
        source: &Path,
        run: &ContentRun,
    ) -> bool {
        let blank = self.blank_image(canvas, run.images);
        let Some(textures) = sampler_textures(canvas, run.images, blank) else { return false };
        let key = program_key(source, Variant::Input, run.images);
        let (Ok(input), Ok(blurred), Ok(target)) = (
            canvas.get_native_texture(run.input),
            canvas.get_native_texture(run.blurred),
            canvas.get_native_texture(run.target),
        ) else {
            return false;
        };
        let Ok(size) = canvas.image_size(run.target) else { return false };
        // SAFETY: caller's contract.
        let Some((vao, buffer)) = (unsafe { self.ensure_quad(gl) }) else { return false };
        // SAFETY: caller's contract.
        if !unsafe { self.ensure_program(gl, &key, run.images) } {
            return false;
        }
        // SAFETY: caller's contract.
        let Some(framebuffer) = (unsafe { self.ensure_framebuffer(gl) }) else { return false };
        let Some((_, Some(program))) = self.programs.get(&key) else { return false };
        // Clip space to the target's own rows (the top is the last), `v_uv` in box fractions.
        let [x, y, w, h] = run.rect;
        let [left, top, width, height] = run.drawn;
        let mut corners = [0.0; 16];
        let ends = [(left, top), (left + width, top), (left, top + height), (left + width, top + height)];
        for (corner, (u, v)) in corners.as_chunks_mut().0.iter_mut().zip(ends) {
            *corner = [2.0 * u - 1.0, 1.0 - 2.0 * v, x + u * w, y + v * h];
        }
        // SAFETY: caller's contract.
        unsafe {
            quad_pass(
                gl,
                canvas,
                (program.program, framebuffer),
                (vao, buffer),
                &corners,
                (true, 2 + textures.len()),
                |gl| {
                    attach(gl, target, size, run.size);
                    if run.drawn != [0.0, 0.0, 1.0, 1.0] {
                        gl.clear_color(0.0, 0.0, 0.0, 0.0);
                        gl.clear(glow::COLOR_BUFFER_BIT);
                    }
                    gl.uniform_4_f32_slice(program.input_box.as_ref(), &used_box(size, run.size));
                    gl.active_texture(glow::TEXTURE1);
                    gl.bind_texture(glow::TEXTURE_2D, Some(blurred));
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(input));
                    gl.uniform_1_i32(program.input.as_ref(), 0);
                    gl.uniform_1_i32(program.input_blurred.as_ref(), 1);
                    bind_samplers(gl, program, 2, &textures);
                    gl.uniform_4_f32_slice(program.input_rect.as_ref(), &run.rect);
                    let (logical_width, logical_height) = run.logical_size;
                    let outline = LogicalRect { x: 0.0, y: 0.0, width: logical_width, height: logical_height };
                    gl.uniform_1_f32(program.progress.as_ref(), run.progress);
                    Self::set_shape(gl, program, &run.radii, outline, run.logical_size);
                    Self::set_params(gl, program, run.params);
                    gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                },
            );
        }
        true
    }
}

/// Each entry's native texture and size. One with none, or whose texture is gone, reads `blank`, a
/// transparent pixel; `None` only when that is missing too.
fn sampler_textures(
    canvas: &Canvas<OpenGl>,
    images: &[(&str, Option<ImageId>)],
    blank: Option<ImageId>,
) -> Option<Vec<SamplerTexture>> {
    let native = |id: Option<ImageId>| Some((canvas.get_native_texture(id?).ok()?, canvas.image_size(id?).ok()?));
    images.iter().map(|(_, id)| native(*id).or_else(|| native(blank))).collect()
}

/// A program per file *and* variant (one file may be a transition, a `shader` node and an
/// `effect.shader`, assembled differently) *and* `images` names, which the source declares.
type ProgramKey = (PathBuf, Variant, String);

fn program_key(path: &Path, variant: Variant, images: &[(&str, Option<ImageId>)]) -> ProgramKey {
    let names: Vec<&str> = images.iter().map(|(name, _)| *name).collect();
    (path.to_path_buf(), variant, names.join(","))
}

/// Binds `textures` to the units from `first` and sets each sampler and `_size`. [`settle`] unbinds
/// the units; the parser caps the count at `MAX_SHADER_IMAGES`.
///
/// # Safety
///
/// The context is current and `program` is in use.
unsafe fn bind_samplers(gl: &glow::Context, program: &Program, first: u32, textures: &[SamplerTexture]) {
    // SAFETY: caller's contract.
    unsafe {
        for (unit, ((sampler, size), (texture, (width, height)))) in (first..).zip(program.images.iter().zip(textures))
        {
            gl.active_texture(glow::TEXTURE0 + unit);
            gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
            gl.uniform_1_i32(sampler.as_ref(), unit as i32);
            gl.uniform_2_f32(size.as_ref(), *width as f32, *height as f32);
        }
    }
}

/// A finite, positive dimension, or `None`. Sizes below one are legitimate and must not be clamped
/// up to it; zero and negative ones have no quad to draw.
fn positive(value: f32) -> Option<f32> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// The quad's four corners as `(clip-space position, unit-square coordinate)` pairs, with the
/// node's transform applied and the target's own origin subtracted.
fn quad_corners(
    rect: LogicalRect,
    transform: Option<node::Affine>,
    target_size: (f32, f32),
    target_origin: (f32, f32),
) -> [[f32; 4]; 4] {
    let (target_width, target_height) = (target_size.0.max(1.0), target_size.1.max(1.0));
    let corner = |u: f32, v: f32| {
        let (mut x, mut y) = (rect.x + u * rect.width, rect.y + v * rect.height);
        if let Some(matrix) = transform {
            // femtovg's `Transform2D` order, which is what `Draw::Transformed` hands the canvas.
            (x, y) = node::apply_affine(matrix, x, y);
        }
        // Into the target, then into clip space, with y flipped: GL's origin is the bottom left.
        let ndc_x = (x - target_origin.0) / target_width * 2.0 - 1.0;
        let ndc_y = 1.0 - (y - target_origin.1) / target_height * 2.0;
        [ndc_x, ndc_y, u, v]
    };
    [corner(0.0, 0.0), corner(1.0, 0.0), corner(0.0, 1.0), corner(1.0, 1.0)]
}
