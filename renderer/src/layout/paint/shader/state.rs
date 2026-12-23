//! The GL state a shader run changes, and putting it back.

use femtovg::Canvas;
use femtovg::renderer::OpenGl;
use glow::HasContext;

use super::ShaderStage;

/// A quad over a whole target, in GL's row order: clip x, y, then the texture's u, v per corner.
pub(super) const WHOLE: [f32; 16] =
    [-1.0, -1.0, 0.0, 0.0, 1.0, -1.0, 1.0, 0.0, -1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];

impl ShaderStage {
    /// The framebuffer every pass draws through, created on first use.
    ///
    /// # Safety
    ///
    /// The context is current.
    pub(super) unsafe fn ensure_framebuffer(&mut self, gl: &glow::Context) -> Option<glow::Framebuffer> {
        if self.framebuffer.is_none() {
            // SAFETY: caller's contract.
            self.framebuffer = unsafe { gl.create_framebuffer() }.ok();
        }
        self.framebuffer
    }
}

/// Draws into the `used` top-left of `target`, allocated at `size`: its last GL rows, as femtovg
/// draws a `FLIP_Y` image's (ADR-0370). [`quad_pass`] detaches it after.
///
/// # Safety
///
/// Inside a [`quad_pass`] `draw`, with `target` a live texture of the context.
pub(super) unsafe fn attach(gl: &glow::Context, target: glow::Texture, size: (usize, usize), used: (usize, usize)) {
    // SAFETY: caller's contract.
    unsafe {
        gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(target), 0);
        gl.viewport(0, (size.1 - used.1) as i32, used.0 as i32, used.1 as i32);
    }
}

/// The `vec4` a pass reads a texture allocated at `size` through when only its `used` top-left
/// holds pixels: that part's span, then half a texel, both as fractions of the texture. A read
/// clamped to the span inset by half a texel is `CLAMP_TO_EDGE` at the used part's edge (ADR-0370).
pub(super) fn used_box(size: (usize, usize), used: (usize, usize)) -> [f32; 4] {
    let (width, height) = (size.0 as f32, size.1 as f32);
    [used.0 as f32 / width, used.1 as f32 / height, 0.5 / width, 0.5 / height]
}

/// The engine passes' GLSL head: `read` samples `uv` of a texture's used part, GL's row order, through
/// its [`used_box`].
pub(super) const PASS_HEAD: &str = r#"#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 fragColor;
vec4 read(sampler2D tex, vec4 box, vec2 uv) {
    vec2 p = clamp(vec2(uv.x, 1.0 - uv.y) * box.xy, box.zw, box.xy - box.zw);
    return texture(tex, vec2(p.x, 1.0 - p.y));
}
"#;

/// Uses `program` with the quad bound and `corners` uploaded to it.
///
/// # Safety
///
/// The context is current, and `program`, `vao` and `buffer` belong to it.
pub(super) unsafe fn bind_quad(
    gl: &glow::Context,
    program: glow::Program,
    (vao, buffer): (glow::VertexArray, glow::Buffer),
    corners: &[f32; 16],
) {
    // SAFETY: caller's contract.
    unsafe {
        gl.use_program(Some(program));
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, corners.map(f32::to_ne_bytes).as_flattened(), glow::STREAM_DRAW);
    }
}

/// One quad pass into `framebuffer`: `program` draws `corners` with blend and every test off, and
/// the framebuffer, viewport and state femtovg left are put back before it records again. `draw`
/// attaches each target, sets its viewport, textures and uniforms, and draws. `flush` drains
/// femtovg first when `draw` reads a texture femtovg drew this frame; `texture_units` is how many
/// units from `TEXTURE0` `draw` binds.
///
/// # Safety
///
/// The context is current, and `program`, `quad` and `framebuffer` belong to it.
pub(super) unsafe fn quad_pass(
    gl: &glow::Context,
    canvas: &mut Canvas<OpenGl>,
    (program, framebuffer): (glow::Program, glow::Framebuffer),
    (vao, buffer): (glow::VertexArray, glow::Buffer),
    corners: &[f32; 16],
    (flush, texture_units): (bool, usize),
    draw: impl FnOnce(&glow::Context),
) {
    if flush {
        crate::layout::paint::flush(canvas);
    }
    // SAFETY: caller's contract.
    unsafe {
        let previous = gl.get_parameter_framebuffer(glow::FRAMEBUFFER_BINDING);
        let mut viewport = [0; 4];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
        bind_quad(gl, program, (vao, buffer), corners);
        for slot in [glow::BLEND, glow::DEPTH_TEST, glow::STENCIL_TEST, glow::CULL_FACE, glow::SCISSOR_TEST] {
            gl.disable(slot);
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        draw(gl);
        // A deleted texture still attached to a framebuffer keeps its storage.
        gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, None, 0);
        gl.bind_framebuffer(glow::FRAMEBUFFER, previous);
        gl.viewport(viewport[0], viewport[1], viewport[2], viewport[3]);
        settle(gl, texture_units);
    }
}

/// Puts back what femtovg leaves after a flush, once a run has bound `texture_units` units. Constants,
/// not a `glGet` of each value first: the reads cost 10.7 us a run (#196).
///
/// Everything else a run changes, femtovg sets before it draws: at the head of every flush its
/// program, blend and test toggles, vertex state and the two units it samples; per command the blend
/// function, and the scissor box with each clear. It never sets a blend equation, and runs only ever set GL's default. Runs
/// leave the depth, stencil and cull tests off, as a flush does, and never touch the colour mask.
///
/// # Safety
///
/// The context is current.
pub(super) unsafe fn settle(gl: &glow::Context, texture_units: usize) {
    // SAFETY: caller's contract.
    unsafe {
        gl.use_program(None);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        for unit in (0..texture_units).rev() {
            gl.active_texture(glow::TEXTURE0 + unit as u32);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        gl.enable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);
    }
}
