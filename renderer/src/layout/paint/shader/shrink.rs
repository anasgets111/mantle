//! The engine's area average, which reads a capture's full frame into the picture it is shown as.

use std::path::Path;

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, ImageId};
use glow::HasContext;

use super::ShaderStage;
use super::state::{WHOLE, quad_pass};
use crate::image::capture::DamageRect;

/// The mean of the `u_ratio` source pixels under each output one, a read at most every pixel. Rows run
/// top down in both, as femtovg uploads an image. The source may be the corner of a larger texture.
const SHRINK: &str = r#"#version 300 es
precision highp float;
uniform sampler2D u_source;
uniform vec2 u_size;
uniform vec2 u_ratio;
out vec4 fragColor;
void main() {
    vec2 corner = (gl_FragCoord.xy - 0.5) * u_ratio;
    vec2 taps = clamp(ceil(u_ratio), 1.0, 64.0);
    vec4 sum = vec4(0.0);
    for (float y = 0.5; y < taps.y; y++) {
        for (float x = 0.5; x < taps.x; x++) {
            vec2 at = clamp(corner + vec2(x, y) / taps * u_ratio, vec2(0.5), u_size - 0.5);
            sum += texture(u_source, at / vec2(textureSize(u_source, 0)));
        }
    }
    fragColor = sum / (taps.x * taps.y);
}
"#;

/// One read: the `size` corner of `from` averaged over the whole of `to`, whose `parts` alone are drawn.
pub struct Shrink {
    pub from: ImageId,
    pub size: (u32, u32),
    pub to: ImageId,
    pub to_size: (u32, u32),
    pub parts: Vec<DamageRect>,
}

/// [`SHRINK`] linked, and its uniforms.
pub(super) struct Shrinking {
    pub(super) program: glow::Program,
    size: Option<glow::UniformLocation>,
    ratio: Option<glow::UniformLocation>,
}

impl ShaderStage {
    /// Runs `passes` in order; `false`, drawing nothing, when [`SHRINK`] will not build or a texture is
    /// gone. No passes only builds it.
    ///
    /// # Safety
    ///
    /// As [`ShaderStage::draw`].
    pub unsafe fn shrink(&mut self, gl: &glow::Context, canvas: &mut Canvas<OpenGl>, passes: &[Shrink]) -> bool {
        // SAFETY: caller's contract.
        let (quad, framebuffer) = unsafe { (self.ensure_quad(gl), self.ensure_framebuffer(gl)) };
        if self.shrinking.is_none() {
            // SAFETY: caller's contract.
            self.shrinking = Some(unsafe {
                self.link(gl, Path::new("<engine shrink>"), SHRINK).map(|program| Shrinking {
                    program,
                    size: gl.get_uniform_location(program, "u_size"),
                    ratio: gl.get_uniform_location(program, "u_ratio"),
                })
            });
        }
        let (Some(quad), Some(framebuffer), Some(Some(shrinking))) = (quad, framebuffer, &self.shrinking) else {
            return false;
        };
        let textures: Result<Vec<_>, _> = passes
            .iter()
            .map(|pass| Ok((canvas.get_native_texture(pass.from)?, canvas.get_native_texture(pass.to)?)))
            .collect::<Result<_, femtovg::ErrorKind>>();
        let Ok(textures) = textures else { return false };
        if passes.is_empty() {
            return true;
        }
        // SAFETY: caller's contract; the sampler is unit 0, a uniform's initial value.
        unsafe {
            quad_pass(gl, canvas, (shrinking.program, framebuffer), quad, &WHOLE, (false, 1), |gl| {
                gl.active_texture(glow::TEXTURE0);
                for (pass, (from, to)) in passes.iter().zip(textures) {
                    let (color, target) = (glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D);
                    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, color, target, Some(to), 0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(from));
                    let (width, height) = (pass.size.0 as f32, pass.size.1 as f32);
                    gl.uniform_2_f32(shrinking.size.as_ref(), width, height);
                    let (to_width, to_height) = (pass.to_size.0 as f32, pass.to_size.1 as f32);
                    gl.uniform_2_f32(shrinking.ratio.as_ref(), width / to_width, height / to_height);
                    for part in &pass.parts {
                        gl.viewport(part.x as i32, part.y as i32, part.width as i32, part.height as i32);
                        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    }
                }
            });
        }
        true
    }
}
