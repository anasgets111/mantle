use std::path::PathBuf;
use std::time::{Duration, Instant};

use mlua::Value;

use super::easing::Easing;
use crate::layout::node::input::required_duration;
use crate::layout::node::prop::Prop;
use crate::layout::node::properties::Property;
#[cfg(test)]
use crate::layout::node::shader_inputs::{Images, Params};
use crate::layout::node::shader_inputs::{
    ShaderImage, ShaderParam, absolute_shader, parse_shader_images, parse_shader_params,
};
use crate::layout::node::{LayoutError, invalid, optional_table};
use crate::lua::luacats::{lua_shape, spelled};

// ADR-0181: how a `retain`ing image crosses from the picture it is holding to the one that has
// just landed.
lua_shape! {
    /// `image.transition`. Unknown keys are refused.
    #[class = "Transition"]
    #[derive(Debug, Clone, PartialEq)]
    pub struct TransitionInput {
        /// Required, ms `[1, 60000]`.
        pub duration: Duration,
        /// Default `"in_out_quad"`; drives `u_progress`.
        pub easing: Option<Easing>,
        // The config's own file: `layout::paint::shader` compiles it and owns nothing about what it
        // draws.
        /// Absolute, or `~/` under `$HOME`, `.frag` path replacing the built-in dissolve, e.g. `mantle.config_dir .. "/shaders/wipe.frag"` (ADR-0184). Recompiled when the file changes.
        ///
        /// Shader contract. The engine prepends `#version 300 es`, `highp` precision, its declarations and `#line 1`; write `void main()`:
        /// - `v_uv`: box coordinates `0..1`, top-left origin, y down.
        /// - `u_progress`: eased progress, clamped to `0..1`. `u_size`: node size in logical px.
        /// - `mantle_from(uv)`, `mantle_to(uv)`: outgoing and incoming pictures, premultiplied and already placed by `fit`; transparent outside the picture.
        /// - `u_from_rect`, `u_to_rect`: each picture's `(x, y, w, h)` in box fractions (may exceed `0..1` under `"cover"`).
        /// - Output: premultiplied RGBA in `fragColor`, same colour space as the inputs. The engine applies `opacity` after.
        /// - Names starting `u_` or `mantle_` are reserved. A shader that fails to compile or link, or declares a uniform other than `float`/`vec2`-`vec4` or an array of one, logs once and falls back to the dissolve. A shader that hangs the GPU hangs the session.
        pub shader: Option<PathBuf>,
        /// Uniform values by name: a finite number for `float`, a list of up to 4096 for `vec2`-`vec4` or an array of either, flattened. Missing uniforms are `0`; unknown names are ignored. Refused without `shader`.
        pub params: Value as Option<Params>,
        /// Sampler names to `.png`, `.jpg`, `.jpeg` or `.webp` paths, absolute or `~/` under `$HOME`, as `shader.images`; each declares `uniform sampler2D name` and `uniform vec2 name_size`. Refused without `shader`.
        pub images: Value as Option<Images>,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransitionSpec {
    pub duration: Duration,
    pub easing: Easing,
    pub shader: Option<PathBuf>,
    pub params: Vec<ShaderParam>,
    pub images: Vec<ShaderImage>,
}

spelled!(TransitionSpec => TransitionInput::lua());

/// `transition = { duration = 700, easing = "in_out_cubic" }` on an `image`. The `duration` is
/// required: a dissolve with no length is a snap, and `retain` on its own is already that.
impl Prop for TransitionSpec {
    type Out = Option<TransitionSpec>;
    fn read(_: &Property, value: Option<&Value>) -> Result<Option<TransitionSpec>, LayoutError> {
        let Some(table) = optional_table("transition", "a table of transition fields", value)? else { return Ok(None) };
        TransitionInput::read("transition", table)?.into_transition().map(Some)
    }
}

impl TransitionInput {
    fn into_transition(self) -> Result<TransitionSpec, LayoutError> {
        let Self { duration, easing, shader, params, images } = self;
        let duration = required_duration("transition", Some(duration))?;
        shader.as_deref().map(|path| absolute_shader("transition.shader", path)).transpose()?;
        let params = parse_shader_params("transition.params", &params)?;
        if shader.is_none() && !params.is_empty() {
            return Err(invalid("transition.params", "there is no `shader` for these to reach"));
        }
        let images = parse_shader_images("transition.images", &images)?;
        if shader.is_none() && !images.is_empty() {
            return Err(invalid("transition.images", "there is no `shader` for these to reach"));
        }
        Ok(TransitionSpec { duration, easing: easing.unwrap_or_default(), shader, params, images })
    }
}

/// One cross-dissolve in flight on an `image` (ADR-0181), started by the frame the incoming texture
/// landed on and dropped the moment its duration is up.
#[derive(Debug, Clone, PartialEq)]
pub struct Dissolve {
    /// The source being crossed away from: what the node displayed when the incoming was first
    /// drawn. `ResolvedNode::displayed_source` has already moved on to the incoming by then, so
    /// the outgoing has nowhere else to live.
    pub from: String,
    /// The source being crossed to. Held rather than read off the node, because a pass may resolve
    /// a third source while this run is still going and a run whose destination moved under it
    /// drops the picture it was halfway to (ADR-0183). The successor waits for this run to end.
    pub to: String,
    pub started: Instant,
    pub spec: TransitionSpec,
    /// Eased 0..1 as of the last advance, and what `layout::paint` draws the incoming at. Held
    /// rather than read off the clock at paint time for the reason a tween writes its value into
    /// `properties`: the display list is built once and compared for equality, so the number in it
    /// has to be a number a pass decided, not one that moves under the comparison.
    pub progress: f32,
}

impl Dissolve {
    pub fn start(from: String, to: String, spec: TransitionSpec, now: Instant) -> Self {
        Self { from, to, started: now, spec, progress: 0.0 }
    }

    /// Advances to `now`. `false` once the dissolve is over, which is the caller's cue to drop it
    /// and leave the node drawing the source it named.
    pub fn advance(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= self.spec.duration {
            return false;
        }
        // Clamped, unlike a tween's value: `Easing::apply` clamps its input and not its output, so
        // Back, Elastic and Bounce all leave [0, 1], and this number is drawn as an alpha rather
        // than handed to a property parser that would refuse it (ADR-0183).
        let eased = self.spec.easing.apply(elapsed.as_secs_f32() / self.spec.duration.as_secs_f32());
        self.progress = eased.clamp(0.0, 1.0);
        true
    }
}
